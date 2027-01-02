use super::*;

impl HostRouter {
    pub fn new(hub: Arc<Hub>, host_id: impl Into<String>, identity: HostIdentity) -> Self {
        let first_start = hub.claim_transport_startup_cleanup();
        let attachment_ttl_ms = attachment_ttl_ms();
        if attachment_ttl_ms > 24 * 60 * 60 * 1000 {
            logging::warn(
                LogFields::new("attachment", "ttl_exceeds_access_retention")
                    .with_error_code("attachment_ttl_too_long"),
                &format!(
                    "attachment TTL {attachment_ttl_ms} ms exceeds the default Access retention; verify storage.retention is raised before serving"
                ),
            );
        }
        let metrics = Arc::new(AttachmentMetrics::default());
        // Spool files live in a per-state-directory subdirectory of the Host
        // temporary directory. TMPDIR still controls the disk used for spooling
        // (so an ENOSPC drill is meaningful), while the state-dir-derived name
        // gives startup an exact set of crash leftovers to reap.
        let spool_dir = attachment_spool_directory(&hub);
        if let Err(error) = std::fs::create_dir_all(&spool_dir) {
            logging::warn(
                LogFields::new("attachment", "spool_directory_failed")
                    .with_error_code("attachment_spool_unavailable"),
                &format!("attachment spool directory could not be created: {error}"),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o700));
        }
        if first_start {
            let removed = crate::transport::attachment_spool::cleanup_spool_directory(&spool_dir);
            if removed > 0 {
                logging::info(
                    LogFields::new("attachment", "spool_recovered"),
                    &format!("attachment spool recovered files={removed}"),
                );
            }
        }
        // Session attachment staging is process-scoped scratch space below the
        // Hub data directory. The state lock proves no other writer is alive, so
        // every session directory found at startup is a previous-process
        // leftover and is removed before any prompt can stage a new file.
        let staging_root = crate::transport::staging::staging_root(&hub.config().state_dir);
        if let Err(error) = std::fs::create_dir_all(&staging_root) {
            logging::warn(
                LogFields::new("attachment", "staging_directory_failed")
                    .with_error_code("staging_unavailable"),
                &format!("attachment staging directory could not be created: {error}"),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&staging_root, std::fs::Permissions::from_mode(0o700));
        }
        if first_start {
            let recovered = crate::transport::staging::cleanup_startup(&hub.config().state_dir);
            if recovered > 0 {
                logging::info(
                    LogFields::new("attachment", "staging_recovered"),
                    &format!("attachment staging recovered session_dirs={recovered}"),
                );
            }
        }
        let channel_authority = hub.authority().map(|binding| binding.authority);
        let router = Self {
            hub,
            host_id: host_id.into(),
            identity,
            pending: Mutex::new(HashMap::new()),
            pairing_pending: Mutex::new(HashMap::new()),
            completed_pairings: Mutex::new(HashMap::new()),
            active_pairing_token: Mutex::new(None),
            pairing_completion: Mutex::new(None),
            channel_registry: Arc::new(ChannelRegistry::new()),
            waits: wait::ScopedWaits::default(),
            #[cfg(feature = "test-support")]
            fixture_wait_limit_ms: AtomicU64::new(u64::MAX),
            #[cfg(feature = "test-support")]
            fixture_answer_limit_ms: AtomicU64::new(30_000),
            #[cfg(feature = "test-support")]
            fixture_reply_drop: Mutex::default(),
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            channel_authority: Mutex::new(channel_authority),
            diagnostics: Mutex::new(None),
            hub_metrics: Mutex::new(None),
            alert_metrics: Arc::new(crate::transport::alert_metrics::AlertMetrics::default()),
            authority_public_key: Mutex::new(None),
            session_authorities: Arc::new(Mutex::new(HashMap::new())),
            cloud_route: Mutex::new(None),
            standalone_selected: AtomicBool::new(false),
            route_challenge: crate::util::random_hex(16),
            outbox: Arc::new(Mutex::new(None)),
            dispatcher: Arc::new(DevicePathDispatcher::new()),
            // Seed from wall-clock milliseconds so a restarted Host publishes
            // versions higher than the previous process's last broadcast; the
            // client dedupes with `version > seen` across reconnects and Host
            // restarts. Coalescing caps growth well below the clock rate.
            catalog_version: Arc::new(AtomicU64::new(
                u64::try_from(crate::util::now_unix_ms()).unwrap_or(0),
            )),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview_trace: std::sync::OnceLock::new(),
            access: Arc::new(Mutex::new(None)),
            host_directory: Mutex::new(None),
            attachment_flights: Mutex::new(HashMap::new()),
            spool_dir,
            attachment_ttl_ms,
            attachment_min_remaining_ms: attachment_min_remaining_ms(attachment_ttl_ms),
            attachment_max_bytes: AtomicU64::new(attachment_max_bytes()),
            attachment_native_chunk_bytes: std::env::var("WHALEREIN_ATTACHMENT_MAX_CHUNK_BYTES")
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|value| *value > 0)
                .map_or(NATIVE_ATTACHMENT_CHUNK_BYTES, |value| {
                    value.min(NATIVE_ATTACHMENT_CHUNK_BYTES)
                }),
            verify_cache: Arc::new(
                crate::transport::attachment_verify_cache::AttachmentVerifyCache::new(
                    attachment_verify_positive_ms(),
                    attachment_verify_negative_ms(),
                    attachment_verify_capacity(),
                ),
            ),
            metrics,
            maintenance_started: AtomicBool::new(false),
            session_alerts_started: AtomicBool::new(false),
            retained_session_alerts: Mutex::new(None),
            revocations_pending: AtomicBool::new(false),
            revocation_gate: RevocationGate::default(),
            relay_link: AtomicU8::new(LINK_CONNECTING),
            disconnect_times: Mutex::new(std::collections::VecDeque::new()),
            ready_since: Mutex::new(None),
            disconnect_notify: Arc::new(tokio::sync::Notify::new()),
            shutdown_tx: tokio::sync::watch::channel(false).0,
            #[cfg(test)]
            spool_fail_next: AtomicBool::new(false),
        };
        router.ensure_maintenance();
        router
    }

    /// Record that this router is the composed relay for the explicitly
    /// selected Standalone service.
    ///
    /// Readiness must not infer Standalone selection from a placeholder
    /// authority binding: a Cloud-composed router, or an authority rebound
    /// after composition, is not a ready Standalone relay.
    pub fn select_standalone_service(&self) {
        self.standalone_selected.store(true, Ordering::Release);
    }

    /// Whether this router was explicitly selected and composed for
    /// Standalone.
    pub fn is_standalone_selected(&self) -> bool {
        self.standalone_selected.load(Ordering::Acquire)
    }

    /// Attachment counters owned by this router, rendered by the unified
    /// `/metrics` surface.
    pub fn attachment_metrics(&self) -> Arc<AttachmentMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Start the loopback observability listener for an embedded relay host.
    ///
    /// Returns `None` when `WHALEREIN_HUB_METRICS_ADDR` is unset; an embedded
    /// relay must not open a listener the operator did not ask for. When set,
    /// the address is validated as loopback and the listener serves the unified
    /// [`HubMetrics`] — including this router's attachment counters — on the
    /// same `/metrics`, `/healthz`, `/readyz` and `/debug/state` surface as the
    /// app runtime.
    ///
    /// The app runtime composes its own listener from its richer probe, so it
    /// must not call this a second time: that would bind the configured port
    /// twice.
    pub async fn start_metrics_server(
        self: &Arc<Self>,
        metrics: Arc<HubMetrics>,
    ) -> io::Result<Option<HealthServer>> {
        metrics.set_attachment_metrics(self.attachment_metrics());
        self.set_hub_metrics(Arc::clone(&metrics));
        let probe: Arc<dyn HealthProbe> = Arc::new(RouterHealthProbe {
            router: Arc::downgrade(self),
        });
        HealthServer::start_if_configured(probe, metrics).await
    }

    /// Test seam for metrics produced by one router.
    #[cfg(test)]
    pub(crate) fn metrics_snapshot(&self) -> String {
        self.metrics.render()
    }

    /// Display-safe snapshot of the live channel and watch state owned by the
    /// runtime. The snapshot carries opaque Host-local ids only.
    pub fn channel_summaries(
        &self,
    ) -> (
        Vec<crate::runtime::ChannelSummary>,
        Vec<crate::runtime::WatchSummary>,
    ) {
        self.channel_registry.summaries()
    }

    /// Install the process diagnostics ring owned by the app runtime.
    ///
    /// The same ring backs `/debug/state`, the Host snapshot and doctor, so a
    /// router-recorded transport or channel error is visible on every surface.
    pub fn set_diagnostics(&self, diagnostics: Arc<Diagnostics>) {
        *self
            .diagnostics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(diagnostics);
    }

    /// Install the process metrics owned by the app runtime.
    ///
    /// The router reads cloud reconnects and the last ready timestamp from this
    /// handle instead of synthesising them at snapshot time. The alert-lane
    /// counters owned by the router are registered here so `/metrics` renders
    /// one surface without an extra composition step.
    pub fn set_hub_metrics(&self, metrics: Arc<HubMetrics>) {
        metrics.set_alert_metrics(Arc::clone(&self.alert_metrics));
        *self
            .hub_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(metrics);
    }

    /// Host session-alert lane counters recorded by the monitor and transport.
    pub(crate) fn alert_metrics(&self) -> Arc<crate::transport::alert_metrics::AlertMetrics> {
        Arc::clone(&self.alert_metrics)
    }

    pub(crate) fn diagnostics(&self) -> Option<Arc<Diagnostics>> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn hub_metrics(&self) -> Option<Arc<HubMetrics>> {
        self.hub_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether an authoritative revocation replay is still outstanding.
    pub(crate) fn revocations_pending(&self) -> bool {
        self.revocations_pending.load(Ordering::SeqCst)
    }

    pub(crate) fn set_revocations_pending(&self, pending: bool) {
        self.revocations_pending.store(pending, Ordering::SeqCst);
    }

    /// Fence new channels until Access replays its authoritative revocations.
    /// Called on every WebSocket connect, before requests can deliver a
    /// handshake.
    pub(crate) fn note_transport_connected(&self) {
        self.revocation_gate.reset();
        self.set_revocations_pending(true);
    }

    /// The WebSocket transport completed its handshake. Only this transition
    /// may mark Cloud ready and record the ready timestamp.
    pub fn note_cloud_ready(&self) {
        self.relay_link.store(LINK_READY, Ordering::SeqCst);
        *self
            .ready_since
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(std::time::Instant::now());
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Ready);
            metrics.mark_cloud_ready(crate::util::now_unix_ms());
        }
    }

    /// The WebSocket connection was lost or failed to reconnect. Always records
    /// into the 10-minute disconnect sliding window (waking urgent route checks
    /// once >= 3 disconnects accumulate), while only transitioning link state
    /// from `ready` -> `degraded`.
    pub(crate) fn note_cloud_lost(&self) {
        const WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
        const URGENT_THRESHOLD: usize = 3;
        // The serving connection is gone, so its event queue can no longer
        // deliver anything. Detach it before the reconnect wait so background
        // publishers (the session alert monitor) see that there is no
        // connected transport and release their adapter watches instead of
        // consuming transitions that cannot be forwarded.
        self.detach_outbox();
        *self
            .ready_since
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        let now = std::time::Instant::now();
        let count = {
            let mut guard = self
                .disconnect_times
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            while guard
                .front()
                .is_some_and(|ts| now.saturating_duration_since(*ts) > WINDOW)
            {
                guard.pop_front();
            }
            guard.push_back(now);
            guard.len()
        };
        if count >= URGENT_THRESHOLD {
            // Keep one permit if the idle monitor is currently busy in a route
            // check. `notify_waiters` only wakes already-registered waiters, so
            // a threshold crossed between waits would otherwise be forgotten
            // and the next urgent check delayed by the full idle interval.
            self.disconnect_notify.notify_one();
        }
        let previous = self.relay_link.load(Ordering::SeqCst);
        if previous != LINK_READY {
            return;
        }
        self.relay_link.store(LINK_DEGRADED, Ordering::SeqCst);
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Degraded);
        }
    }

    /// Number of abnormal WebSocket disconnects recorded in the last 10 minutes.
    /// Returns 0 (and clears stale history) once the connection has remained
    /// stably `LINK_READY` for at least 60 seconds, so a transient local Wi-Fi
    /// blip or sleep/wake cycle never triggers a false urgent migration later.
    pub fn recent_disconnect_count(&self) -> usize {
        const WINDOW: std::time::Duration = std::time::Duration::from_secs(600);
        const STABLE_CLEAR_AFTER: std::time::Duration = std::time::Duration::from_secs(60);
        let now = std::time::Instant::now();
        if self.relay_link.load(Ordering::SeqCst) == LINK_READY {
            let stable = self
                .ready_since
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .is_some_and(|since| now.saturating_duration_since(since) >= STABLE_CLEAR_AFTER);
            if stable {
                self.disconnect_times
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clear();
                return 0;
            }
        }
        let mut guard = self
            .disconnect_times
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        while guard
            .front()
            .is_some_and(|ts| now.saturating_duration_since(*ts) > WINDOW)
        {
            guard.pop_front();
        }
        guard.len()
    }

    /// Notifier woken when recent abnormal disconnects reach the urgent threshold.
    pub fn disconnect_notifier(&self) -> Arc<tokio::sync::Notify> {
        Arc::clone(&self.disconnect_notify)
    }

    /// The transport loop ended. Readiness reports `stopped` instead of a
    /// stale `ready` or an invented `connecting`.
    pub fn note_transport_stopped(&self) {
        self.fence_connection();
        self.detach_outbox();
        self.relay_link.store(LINK_STOPPED, Ordering::SeqCst);
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Stopped);
        }
    }

    /// Whether a durable revocation still fences the caller's grant generation.
    ///
    /// Access stamps the active grant generation on every forwarded request and
    /// the newly committed generation on a pairing COMMIT. A revocation only
    /// denies a grant at or below its recorded generation, so a newer grant
    /// created by re-pairing supersedes an older fence. A store failure keeps
    /// the gate closed.
    pub(crate) fn device_revoked(&self, device: &DeviceId, grant_generation: u64) -> bool {
        let Some(binding) = self.hub.authority() else {
            return false;
        };
        let generation = i64::try_from(grant_generation).unwrap_or(i64::MAX);
        match self
            .hub
            .store()
            .revocation_generation(binding.authority.as_str(), device.as_str())
        {
            Ok(Some(revoked)) => revoked >= generation,
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// Persist the grant generation this Host just installed for a Device.
    ///
    /// A revocation notice only revokes the generation it names, so the
    /// installed generation is the durable comparison point that keeps a
    /// delayed replay of an older notice from tearing down a repaired grant.
    pub(crate) fn persist_installed_generation(&self, device: &str, grant_generation: u64) -> bool {
        let Some(binding) = self.hub.authority() else {
            return true;
        };
        let generation = i64::try_from(grant_generation).unwrap_or(i64::MAX);
        match self.hub.store().record_installed_generation(
            binding.authority.as_str(),
            device,
            generation,
            crate::util::now_unix_ms(),
        ) {
            Ok(()) => true,
            Err(_) => {
                self.record_diagnostic(
                    "grant_generation_persist_failed",
                    ErrorLayer::Router,
                    "installed grant generation could not be persisted",
                );
                false
            }
        }
    }

    /// Count each superseded watch baseline once.
    pub(crate) fn record_watch_replacements(&self, replacements: usize) {
        let Some(metrics) = self.hub_metrics() else {
            return;
        };
        for _ in 0..replacements {
            metrics.record_watch_replacement();
        }
    }

    /// Recent diagnostic errors from the installed ring, newest first.
    ///
    /// An embedded router without an installed ring reports no errors; it never
    /// fabricates an empty success.
    pub fn recent_errors(&self) -> Vec<RecentError> {
        self.diagnostics()
            .map(|diagnostics| diagnostics.recent())
            .unwrap_or_default()
    }

    /// Record one display-safe diagnostic and count it once.
    ///
    /// Callers pass a stable code and a redacted summary. The summary is
    /// redacted again by [`Diagnostics`].
    pub fn record_diagnostic(
        &self,
        code: impl Into<String>,
        layer: ErrorLayer,
        message: impl Into<String>,
    ) {
        let Some(diagnostics) = self.diagnostics() else {
            return;
        };
        diagnostics.record_error(code, layer, None::<String>, message);
        if let Some(metrics) = self.hub_metrics() {
            metrics.record_error();
            metrics.set_recent_errors(diagnostics.len() as u64);
        }
    }

    /// Record one transport-layer diagnostic.
    pub fn record_transport_error(&self, code: impl Into<String>, message: impl Into<String>) {
        self.record_diagnostic(code, ErrorLayer::Transport, message);
    }

    /// Count one completed operation exactly once.
    pub(crate) fn record_operation_outcome(&self, kind: &OperationKind, outcome: OperationOutcome) {
        if let Some(metrics) = self.hub_metrics() {
            metrics.record_operation(kind, outcome);
        }
    }

    /// Display-safe Cloud status derived from the service selection, the
    /// installed route and the process metrics.
    pub fn cloud_status(&self) -> CloudStatus {
        let service = self.hub.service_status();
        let link = self.relay_link.load(Ordering::SeqCst);
        let state = match service.mode {
            None | Some(ServiceMode::Standalone) => CloudState::Disabled,
            Some(ServiceMode::Cloud) => match link {
                LINK_READY => CloudState::Ready,
                LINK_DEGRADED => CloudState::Degraded,
                LINK_STOPPED => CloudState::Stopped,
                _ => CloudState::Connecting,
            },
        };
        let (reconnects, last_ready_unix_ms) = self
            .hub_metrics()
            .map(|metrics| {
                (
                    metrics.cloud_reconnects(),
                    metrics.cloud_last_ready_unix_ms(),
                )
            })
            .unwrap_or((0, None));
        let last_error = if service.mode == Some(ServiceMode::Cloud) {
            self.recent_errors().into_iter().find(|error| {
                // The relay reports its failures on the Transport layer while
                // Cloud-specific failures use Cloud. The owner-facing Cloud
                // notice must show either, never an empty slot because only one
                // layer was accepted. `recent()` is newest-first and the
                // records are already redacted by the diagnostics ring.
                matches!(error.layer, ErrorLayer::Cloud | ErrorLayer::Transport)
            })
        } else {
            // A Standalone Hub has no Cloud status to explain; its transport
            // errors stay in the recent-errors list.
            None
        };
        CloudStatus {
            state,
            authority: None,
            reconnects,
            last_ready_unix_ms,
            last_error,
        }
    }

    /// Build the canonical, display-safe runtime snapshot for diagnostics.
    ///
    /// Sources come from the checked catalog for this authenticated device,
    /// channels and watches from the runtime registry, Cloud counters from the
    /// installed metrics, and recent errors from the installed diagnostics ring.
    /// Nothing here probes a directory or a source again. The catalog check runs
    /// first, so a device without read rights receives the typed denial instead
    /// of channel or Cloud facts.
    pub(crate) fn runtime_snapshot(
        &self,
        device: &DeviceId,
    ) -> Result<RuntimeSnapshot, (ErrorCode, String)> {
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        let now = crate::util::now_unix_ms();
        let cloud = self.cloud_status();
        Ok(self
            .project_snapshot(catalog.instances, cloud, now)
            .with_anonymous_channels())
    }

    /// Snapshot for the embedded relay's loopback `/metrics` listener.
    ///
    /// The embedded Host has no device-scoped request to authenticate, so it
    /// projects the local owner catalog instead. Failures leave the source
    /// gauges empty rather than failing the scrape; attachment and transport
    /// counters stay available regardless.
    pub(crate) fn observability_snapshot(&self) -> RuntimeSnapshot {
        let now = crate::util::now_unix_ms();
        let cloud = self.cloud_status();
        let instances = self.hub.owner_catalog().unwrap_or_default();
        self.project_snapshot(instances, cloud, now)
    }

    /// Project one instance catalog into the canonical snapshot shape.
    pub(crate) fn project_snapshot(
        &self,
        instances: Vec<CatalogInstance>,
        cloud: CloudStatus,
        now: i64,
    ) -> RuntimeSnapshot {
        let (channels, watches) = self.channel_summaries();
        let channel_counts = channel_counts_by_source(&channels);
        let client_counts = self.channel_registry.agent_client_counts();
        let watch_counts = watch_counts_by_source(&watches);
        let recent_errors = self.recent_errors();
        let mut sources: Vec<SourceStatus> = instances
            .into_iter()
            .map(|instance| {
                let product = instance.product_key;
                SourceStatus {
                    clients: if instance.connected {
                        client_counts.get(&instance.public_id).copied().unwrap_or(0) as u64
                    } else {
                        0
                    },
                    agent_id: Some(instance.public_id),
                    profile: instance.profile,
                    status: instance.availability,
                    conflict: instance.conflict,
                    sessions: instance.sessions,
                    last_seen_unix_ms: instance.last_seen_unix_ms,
                    channels: channel_counts.get(product.as_str()).copied().unwrap_or(0),
                    watches: watch_counts.get(product.as_str()).copied().unwrap_or(0),
                    product,
                    label: instance.label,
                    state: source_state(instance.connected, instance.availability),
                    // The catalog carries no attach timestamp and the
                    // diagnostics ring carries no source key, so these two stay
                    // absent instead of being synthesised from snapshot time.
                    last_attached_unix_ms: None,
                    last_error: None,
                }
            })
            .collect();
        if let Some(host) = host_source_status(&channels, &watches) {
            sources.push(host);
        }
        RuntimeSnapshot::at(
            now,
            BuildInfo::current(),
            cloud,
            sources,
            channels,
            watches,
            recent_errors,
        )
        .with_started_at(crate::runtime::process_started_at_unix_ms())
        .with_connected_clients(self.channel_registry.connected_client_count())
    }

    /// Returns the number of currently online client devices attached to this Host.
    pub fn connected_client_count(&self) -> usize {
        self.channel_registry.connected_client_count()
    }

    pub(crate) fn runtime_snapshot_response(
        &self,
        device: &DeviceId,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let snapshot = self.runtime_snapshot(device)?;
        let encoded = snapshot.to_json().map_err(|_| {
            (
                ErrorCode::Internal,
                "runtime snapshot could not be encoded".to_string(),
            )
        })?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::RuntimeSnapshot(
                whalerein_proto::RuntimeSnapshotView { snapshot: encoded },
            )),
            ..Default::default()
        })
    }

    /// Test handle to observe cooperative shutdown of this router's background
    /// loops via `receiver_count()`.
    #[cfg(test)]
    pub(crate) fn shutdown_sender(&self) -> tokio::sync::watch::Sender<bool> {
        self.shutdown_tx.clone()
    }

    /// Start the attachment reaper once. Safe to call from synchronous and
    /// asynchronous contexts; without a Tokio runtime it retries later.
    pub(crate) fn ensure_maintenance(&self) {
        if self.maintenance_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.maintenance_started.store(false, Ordering::SeqCst);
            return;
        };
        // Hold only a weak reference: the maintenance loop must never keep the
        // Hub (and its single-writer state lock) alive after the router drops.
        let hub = Arc::downgrade(&self.hub);
        let metrics = Arc::clone(&self.metrics);
        let shutdown_maintenance = self.shutdown_tx.subscribe();
        runtime.spawn(async move {
            run_attachment_maintenance(hub, metrics, shutdown_maintenance).await;
        });
        let hub_for_catalog = Arc::downgrade(&self.hub);
        let channels = Arc::clone(&self.channel_registry);
        let outbox = Arc::clone(&self.outbox);
        let catalog_version = Arc::clone(&self.catalog_version);
        let host_id = self.host_id.clone();
        let shutdown_broadcaster = self.shutdown_tx.subscribe();
        runtime.spawn(async move {
            run_catalog_broadcaster(
                hub_for_catalog,
                channels,
                outbox,
                catalog_version,
                host_id,
                shutdown_broadcaster,
            )
            .await;
        });
        let hub_for_reconcile = Arc::downgrade(&self.hub);
        let channels_for_reconcile = Arc::clone(&self.channel_registry);
        let shutdown_reconciler = self.shutdown_tx.subscribe();
        runtime.spawn(async move {
            run_catalog_reconciler(
                hub_for_reconcile,
                channels_for_reconcile,
                CATALOG_RECONCILE_INTERVAL,
                shutdown_reconciler,
            )
            .await;
        });
    }

    /// Install the route proof. This is provisioning, not connectivity: it
    /// must never make the Host report Cloud ready before the WebSocket handshake completes.
    pub fn set_cloud_route(&self, route: CloudRoute) {
        *self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(route);
        if self.relay_link.load(Ordering::SeqCst) == LINK_CONNECTING {
            if let Some(metrics) = self.hub_metrics() {
                metrics.set_cloud_state(CloudState::Connecting);
            }
        }
    }

    pub(crate) fn sync_channel_authority(&self) {
        let mut active = self
            .channel_authority
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = self.hub.authority().map(|binding| binding.authority);
        if *active == current {
            return;
        }
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.pairing_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.completed_pairings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.session_authorities
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.channel_registry.reset();
        self.waits.cancel_all();
        *active = current;
    }

    /// Release every installed channel and watch for one Device. Called when
    /// Access reports the Device offline; the ready loop republishes
    /// `connected_clients` from the changed registry.
    ///
    /// The direct paths upgraded from that Device's Access connection are
    /// anchored on it, so they are closed too; keeping one would let an offline
    /// (possibly just revoked) Device continue receiving over a stale path.
    pub(crate) fn release_device(&self, device: &str) {
        if device.is_empty() {
            return;
        }
        self.channel_registry.revoke_devices(&[device.to_string()]);
        self.dispatcher.evict_device(device);
    }

    pub(crate) fn presence_counts(&self) -> (u32, u32) {
        self.sync_channel_authority();
        let agents = self.hub.shared_agent_count().unwrap_or_default();
        let clients = self.channel_registry.connected_client_count();
        (
            u32::try_from(agents).unwrap_or(u32::MAX),
            u32::try_from(clients).unwrap_or(u32::MAX),
        )
    }

    pub(crate) fn sign_readiness(&self, ready: &mut whalerein_proto::HostReady) {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

        let Some(binding) = self.hub.authority() else {
            return;
        };
        let route = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let route = route
            .as_ref()
            .filter(|_| binding.mode == ServiceMode::Cloud);
        if binding.mode == ServiceMode::Cloud && route.is_none() {
            return;
        }
        let now = crate::util::now_unix_ms();
        (ready.agent_count, ready.connected_clients) = self.presence_counts();
        ready.authority_id = hex::encode(sha256_bytes(
            format!(
                "whalerein/v2/readiness-scope|{}",
                binding.authority.as_str()
            )
            .as_bytes(),
        ));
        let display: String = ready
            .display_name
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        let end = (0..=display.len().min(64))
            .rev()
            .find(|&offset| display.is_char_boundary(offset))
            .unwrap_or_default();
        ready.display_name = display[..end].trim().to_owned();
        let (node, incarnation) = if let Some(route) = route {
            ready.route_service = route.service.clone();
            ready.route_environment = route.environment.clone();
            ready.route_challenge.clone_from(&self.route_challenge);
            ready.route_generation = route.generation;
            (route.node_id.as_str(), route.incarnation.as_str())
        } else {
            ("", "")
        };
        let Ok(summary_at) = self.hub.store().record_summary(
            &ready.authority_id,
            ready.route_generation,
            ready.agent_count,
            ready.connected_clients,
            now,
        ) else {
            return;
        };
        ready.summary_at_unix_ms = summary_at;
        ready.route_signed_at_unix_ms = now;
        ready.connected_at_unix_ms = now;
        ready.identity_ed25519_public_key = self.identity.authorization_public_key().to_vec();
        ready.identity_pq_public_key = self.identity.pq_public_key().to_vec();
        let message = format!(
            "whalerein/v1/host-route|attach|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            ready.route_service,
            ready.route_environment,
            self.host_id,
            node,
            incarnation,
            ready.route_challenge,
            ready.route_generation,
            URL_SAFE_NO_PAD.encode(&ready.identity_pq_public_key),
            now,
            URL_SAFE_NO_PAD.encode(&ready.authority_id),
            URL_SAFE_NO_PAD.encode(&ready.display_name),
            ready.agent_count,
            ready.connected_clients,
            ready.summary_at_unix_ms,
        );
        let message = if ready.route_closing {
            message + "|closing"
        } else {
            message
        };
        let signature = self.identity.dual_signature(message.as_bytes());
        ready.route_signature = signature.ed25519().to_vec();
        ready.route_pq_signature = signature.ml_dsa65().to_vec();
    }

    /// Attach this WebSocket connection's control outbox and dedicated live
    /// lane, returning the live lane for the connection writer.
    pub(crate) fn set_outbox(
        &self,
        sender: mpsc::Sender<Outbound>,
        overflow: Arc<OverflowSignal>,
    ) -> Arc<LiveLane> {
        let live = Arc::new(LiveLane::new(LIVE_OUTBOUND_CAPACITY));
        let outbox = Outbox {
            sender,
            live: Arc::clone(&live),
            overflow,
            direct: Some(Arc::downgrade(&self.dispatcher)),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview_trace: self
                .preview_trace
                .get()
                .map(|capture| Arc::new(preview_trace::Queue::new(capture.clone()))),
        };
        *self
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outbox);
        live
    }

    /// Detach the serving connection's event queue on loss or stop.
    ///
    /// Background publishers check this slot before doing work; leaving the
    /// previous connection's queue in place made the session alert monitor's
    /// connected gate permanently true after the first connection. Dropping
    /// the sender also closes the old queue so buffered signals cannot be
    /// mistaken for a live transport.
    ///
    /// The Access anchor that authenticated every direct path is gone with the
    /// connection, so every registered direct path is closed and removed as
    /// well; a replacement connection upgrades again once its anchor and
    /// SIGMA-I session are established.
    fn detach_outbox(&self) {
        *self
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = None;
        self.dispatcher.evict_all();
    }

    /// Test seam: enqueue one session-alert signal on the serving connection's
    /// outbox and report whether the bounded control queue accepted it.
    #[cfg(feature = "test-support")]
    pub fn fixture_queue_session_alert(&self, phase: i32) -> bool {
        self.outbox().is_some_and(|outbox| {
            outbox
                .send(Outbound::SessionAlert {
                    signal: whalerein_proto::SessionAlertSignal {
                        host_id: self.host_id.clone(),
                        route_key: "a".repeat(32),
                        event_id: "b".repeat(32),
                        phase,
                        pending_count: 0,
                        timestamp_unix_ms: crate::util::now_unix_ms(),
                        relay_version: RELAY_VERSION,
                    },
                })
                .is_ok()
        })
    }

    /// Test seam: enqueue one content-free device event on the serving
    /// connection's outbox so a test can fill the bounded control queue.
    #[cfg(feature = "test-support")]
    pub fn fixture_queue_event(&self, device_id: &str) -> bool {
        self.outbox().is_some_and(|outbox| {
            outbox
                .send(Outbound::Event {
                    device_id: device_id.to_owned(),
                    envelope: whalerein_proto::EventEnvelope {
                        host_id: self.host_id.clone(),
                        device_id: device_id.to_owned(),
                        ..Default::default()
                    },
                })
                .is_ok()
        })
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub(super) fn fixture_outbox_preview_trace(&self) -> Option<Arc<preview_trace::Queue>> {
        self.outbox().and_then(|outbox| outbox.preview_trace)
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn enable_fixture_preview_trace(&self, key: [u8; 32]) {
        self.preview_trace
            .get_or_init(|| Arc::new(preview_trace::Capture::new(key)));
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn drain_fixture_preview_trace(&self) -> Option<serde_json::Value> {
        self.preview_trace.get().map(|capture| capture.drain())
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn fixture_preview_clock_ns(&self) -> u64 {
        preview_trace::monotonic_ns()
    }

    /// Attach the Access client used to resolve referenced request bodies.
    /// Set the Host-owned directory metadata reported to Access.
    ///
    /// The value is bounded and control-character-free on the Access side; the
    /// caller passes the same display name a Standalone profile persists, so a
    /// rename reaches both the local windows and the server directory.
    pub fn set_host_directory(
        &self,
        display_name: impl Into<String>,
        os_family: impl Into<String>,
    ) {
        *self
            .host_directory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) =
            Some((display_name.into(), os_family.into()));
    }

    /// The directory metadata reported in `HostReady`.
    ///
    /// An explicit value always wins. Without one, the legacy environment
    /// fallback keeps an existing Cloud deployment's directory entry unchanged.
    pub fn host_directory(&self) -> (String, String) {
        if let Some(directory) = self
            .host_directory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        {
            return directory;
        }
        (
            std::env::var("WHALEREIN_HUB_DISPLAY_NAME").unwrap_or_default(),
            std::env::var("WHALEREIN_HUB_OS").unwrap_or_default(),
        )
    }

    pub fn set_access(&self, access: crate::transport::access::AccessClient) {
        *self
            .access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(access);
        self.ensure_maintenance();
    }

    pub(crate) fn access(&self) -> Option<crate::transport::access::AccessClient> {
        self.access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Answer the internal HostClients probe with the Devices that currently
    /// hold a live Session observation lease. The body is a `HostClients`
    /// message; an empty body would be decoded as "no observing Device".
    pub(crate) fn host_clients(&self, request: &HostRequest) -> HostResult {
        let observing_device_ids = self
            .channel_registry
            .observing_device_ids(crate::util::now_unix_ms());
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        // The node-sync `host_clients` result reuses this message. A live
        // observation lease is the Host's per-device "connected" evidence, and
        // the Host answered, so presence is known rather than unavailable.
        let connected = observing_device_ids
            .iter()
            .map(|device_id| (device_id.clone(), true))
            .collect();
        result.result_body = whalerein_proto::HostClients {
            observing_device_ids,
            presence: "known".into(),
            connected,
        }
        .encode_to_vec();
        result
    }

    pub(crate) fn outbox(&self) -> Option<Outbox> {
        self.outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn fingerprint(&self) -> String {
        self.identity.fingerprint()
    }

    /// Install the pinned Cloud authority verification key before WebSocket starts.
    pub fn set_authority_public_key(&self, key: [u8; 32]) {
        *self
            .authority_public_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(key);
    }

    /// Handle one inbound `HostRequest`. `None` means the request is dropped
    /// without a result (a malformed self-status or an unknown device).
    pub(crate) async fn dispatch(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let metric_kind = direct_operation_kind(&payload);
        let result = self.dispatch_payload(request, device, payload).await;
        if let Some(kind) = metric_kind {
            let outcome = match &result {
                Ok(_) => OperationOutcome::Confirmed,
                Err((code, _)) => outcome_for_error_code(*code),
            };
            self.record_operation_outcome(&kind, outcome);
        }
        result
    }

    pub(crate) async fn dispatch_payload(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let Some(kind) = payload.payload else {
            return Err((ErrorCode::InvalidArgument, "empty request payload".into()));
        };
        match kind {
            request_payload::Payload::Ping(Ping {
                client_time_unix_ms: _,
            }) => Ok(ResponsePayload {
                payload: Some(response_payload::Payload::Pong(Pong {
                    host_time_unix_ms: crate::util::now_unix_ms(),
                })),
                ..Default::default()
            }),
            request_payload::Payload::GetHostCapabilities(query) => {
                let operations = self
                    .hub
                    .agent_operations(device, &query.agent_id)
                    .map_err(hub_error)?;
                Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::HostCapabilities(
                        whalerein_proto::HostCapabilities {
                            model_catalog: operations.contains(&OperationKind::ListModels),
                            model_read: operations.contains(&OperationKind::ReadModel),
                            session_create: operations.contains(&OperationKind::CreateSession),
                            session_fork: operations.contains(&OperationKind::Fork),
                            remote_fs_browse: true,
                            remote_fs_mkdir: true,
                            composer_commands: operations
                                .contains(&OperationKind::ListComposerCommands),
                            file_attachments: true,
                        },
                    )),
                    ..Default::default()
                })
            }
            request_payload::Payload::ListSources(_) => self.list_sources(device),
            request_payload::Payload::ListDirectory(list) => {
                self.list_directory(device, list).await
            }
            request_payload::Payload::SearchWorkspaceFiles(search) => {
                self.search_workspace_files(device, search).await
            }
            request_payload::Payload::CreateDirectory(create) => {
                self.create_directory(device, create).await
            }
            request_payload::Payload::GetRuntimeSnapshot(_) => {
                self.runtime_snapshot_response(device)
            }
            request_payload::Payload::ListSessions(list) => self.list_sessions(device, list).await,
            request_payload::Payload::WatchSession(watch) => {
                self.watch_session(request, device, watch).await
            }
            request_payload::Payload::WaitSession(wait) => {
                self.wait_session(request, device, wait).await
            }
            request_payload::Payload::ReadWaitState(read) => {
                self.read_wait_state(device, read).await
            }
            request_payload::Payload::CancelSessionWait(cancel) => {
                self.cancel_session_wait(request, cancel)
            }
            request_payload::Payload::UnwatchSession(unwatch) => {
                self.unwatch_session(request, &unwatch)
            }
            request_payload::Payload::CheckVersions(check) => {
                self.check_versions(request, device, check).await
            }
            request_payload::Payload::GetSession(get) => self.get_session(device, get),
            request_payload::Payload::ReadMessageReply(reply) => {
                self.read_message_reply(device, reply).await
            }
            request_payload::Payload::ReadPendingQueue(read) => {
                self.operation(
                    request,
                    device,
                    request_payload::Payload::ReadPendingQueue(read),
                )
                .await
            }
            request_payload::Payload::GetCommandResult(get) => self.get_command_result(device, get),
            request_payload::Payload::ReadSessionModel(read) => {
                self.read_session_model(device, read).await
            }
            request_payload::Payload::ListApprovals(list) => {
                self.list_approvals(device, list).await
            }
            request_payload::Payload::ListQuestions(list) => {
                self.list_questions(device, list).await
            }
            request_payload::Payload::GetQuestion(get) => self.get_question(device, get).await,
            request_payload::Payload::CancelQuestionAnswer(cancel) => {
                self.cancel_question_answer(device, cancel)
            }
            request_payload::Payload::GetApproval(get) => self.get_approval(device, get),
            other => match other {
                request_payload::Payload::OpenAttachment(open) => {
                    self.attachment_open(device, &request.channel_id, &request.trace_id, open)
                        .await
                }
                other => self.operation(request, device, other).await,
            },
        }
    }

    pub(crate) fn get_command_result(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetCommandResult,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let row = self
            .hub
            .command_result(device, &request.command_id)
            .map_err(hub_error)?;
        let Some(row) = row else {
            return Ok(ResponsePayload {
                payload: Some(response_payload::Payload::CommandResult(
                    whalerein_proto::CommandResult {
                        found: false,
                        status: whalerein_proto::OnlineStatus::Unknown as i32,
                        ..Default::default()
                    },
                )),
                ..Default::default()
            });
        };
        let (status, error_code) = match row.state {
            crate::store::JournalState::Confirmed => (
                whalerein_proto::OnlineStatus::Succeeded,
                ErrorCode::Unspecified,
            ),
            crate::store::JournalState::Rejected => (
                whalerein_proto::OnlineStatus::Rejected,
                error_code_for(row.code.as_deref()),
            ),
            crate::store::JournalState::Denied => (
                whalerein_proto::OnlineStatus::Rejected,
                error_code_for(row.detail.as_deref()),
            ),
            crate::store::JournalState::FailedBeforeDispatch => (
                whalerein_proto::OnlineStatus::Failed,
                error_code_for(row.code.as_deref()),
            ),
            // An `Admitted` row is the explicit nonterminal in-progress
            // state, the same answer a duplicate command submission receives
            // (`host_accepted`). Only an `Unknown` row is an unconfirmed
            // terminal outcome. Polling clients keep waiting for
            // `received`/`host_accepted` and settle `unknown` as a final
            // uncertainty, so collapsing the two reports a duplicate
            // recovery as settled while its native call is still running.
            crate::store::JournalState::Admitted => (
                whalerein_proto::OnlineStatus::HostAccepted,
                ErrorCode::Unspecified,
            ),
            crate::store::JournalState::Unknown => (
                whalerein_proto::OnlineStatus::Unknown,
                ErrorCode::Unspecified,
            ),
        };
        let result_payload = if status == whalerein_proto::OnlineStatus::Succeeded {
            // A confirmed lifecycle command recovers the same receipt the
            // original reply carried; a generic CommandAccepted would make a
            // successful create/fork look unconfirmed to the caller.
            lifecycle_result_payload(&row)
                .or_else(|| {
                    if row.kind != OperationKind::AnswerQuestion.wire_code() {
                        return None;
                    }
                    let result = serde_json::from_str(row.result.as_deref()?).ok()?;
                    question::receipt_payload(&result).map(|response| response.encode_to_vec())
                })
                .or_else(|| {
                    if row.kind != OperationKind::SetModel.wire_code() {
                        return None;
                    }
                    let result = serde_json::from_str(row.result.as_deref()?).ok()?;
                    model_selection_payload(&result).map(|response| response.encode_to_vec())
                })
                .unwrap_or_else(|| {
                    let message_id = row
                        .result
                        .as_deref()
                        .and_then(|raw| serde_json::from_str::<serde_json::Value>(raw).ok())
                        .and_then(|value| {
                            value
                                .get("message_id")
                                .and_then(|id| id.as_str())
                                .filter(|id| !id.is_empty())
                                .map(str::to_owned)
                        })
                        .unwrap_or_else(|| row.operation_id.clone());
                    ResponsePayload {
                        payload: Some(response_payload::Payload::CommandAccepted(
                            whalerein_proto::CommandAccepted {
                                message_id,
                                delivery_id: row.operation_id.clone(),
                            },
                        )),
                        ..Default::default()
                    }
                    .encode_to_vec()
                })
        } else if status == whalerein_proto::OnlineStatus::Unknown {
            // A Fork that reached the native call and was recovered as
            // uncertain needs the same parent reconcile key as the original
            // reply; otherwise the client cannot offer reconciliation and
            // falls back to a generic unknown outcome. Admitted (still
            // in-flight) and Create rows stay generic.
            fork_unknown_recovery_payload(&row).unwrap_or_default()
        } else {
            Vec::new()
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::CommandResult(
                whalerein_proto::CommandResult {
                    found: true,
                    status: status as i32,
                    result_payload,
                    error_code: error_code as i32,
                },
            )),
            ..Default::default()
        })
    }

    pub(crate) async fn list_approvals(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ListApprovals,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = if request.session_id.is_empty() {
            None
        } else {
            Some(
                PublicSessionId::from_hex(&request.session_id)
                    .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?,
            )
        };
        let approvals = self
            .hub
            .approvals(device, session.as_ref())
            .await
            .map_err(hub_error)?
            .into_iter()
            .map(proto_approval)
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::ApprovalList(
                whalerein_proto::ApprovalList { approvals },
            )),
            ..Default::default()
        })
    }

    pub(crate) fn get_approval(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetApproval,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let id = PublicApprovalId::from_hex(&request.approval_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid approval id".into()))?;
        let approval = self.hub.approval(device, &id).map_err(hub_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::Approval(proto_approval(
                approval,
            ))),
            ..Default::default()
        })
    }

    pub(crate) fn lookup_session_summary(
        &self,
        device: &DeviceId,
        session_id: &str,
    ) -> Result<Option<whalerein_proto::SessionSummary>, (ErrorCode, String)> {
        let id = PublicSessionId::from_hex(session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        for instance in catalog.instances {
            let Ok(list) = self.hub.sessions(device, &instance.public_id) else {
                continue;
            };
            if let Some(session) = list
                .sessions
                .into_iter()
                .find(|session| session.session_id == id)
            {
                return Ok(Some(proto_session(
                    &instance.public_id,
                    &instance.capabilities,
                    list.availability == crate::Availability::Online,
                    session,
                )));
            }
        }
        Ok(None)
    }

    pub(crate) fn get_session(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if let Some(summary) = self.lookup_session_summary(device, &request.session_id)? {
            return Ok(ResponsePayload {
                payload: Some(response_payload::Payload::SessionInfo(summary)),
                ..Default::default()
            });
        }
        Err((ErrorCode::NotFound, "session not found".into()))
    }

    pub(crate) async fn read_session_model(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ReadSessionModel,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let operation = RoutedOperation {
            operation_id: hex::encode(crate::util::random_bytes(16)),
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target: OperationTarget::Session(session),
            kind: OperationKind::ReadModel,
            payload: OperationPayload::None,
            deadline_ms: 30_000,
        };
        let receipt = self
            .hub
            .dispatch(device, operation)
            .await
            .map_err(hub_error)?;
        if receipt.state != ReceiptState::Confirmed {
            return Err((
                error_code_for(receipt.detail.as_deref()),
                receipt
                    .detail
                    .unwrap_or_else(|| "session state is unavailable".into()),
            ));
        }
        let state: Option<crate::RuntimeState> = receipt
            .result
            .and_then(|value| serde_json::from_value(value).ok());
        let model = match state {
            Some(state) => match state.model_read {
                Some(model) => whalerein_proto::SessionModel {
                    pending: model.pending.map(model_choice),
                    last_used: model.last_used.map(model_choice),
                    default_selection: model.default_selection.map(model_choice),
                    default_is_fallback: model.default_is_fallback,
                    next: model.next.map(model_choice),
                    pending_known: model.pending_known,
                },
                None => whalerein_proto::SessionModel {
                    next: state.selected_model.map(|model| {
                        let (provider, model) = model
                            .split_once('/')
                            .map(|(provider, model)| (provider.to_string(), model.to_string()))
                            .unwrap_or_else(|| (String::new(), model));
                        whalerein_proto::ModelChoice {
                            provider,
                            model,
                            effort: state.selected_effort,
                        }
                    }),
                    ..Default::default()
                },
            },
            None => whalerein_proto::SessionModel::default(),
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionModel(model)),
            ..Default::default()
        })
    }

    pub(crate) async fn read_message_reply(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ReadMessageReply,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        // The read is a routed operation so authorization, session visibility
        // and capability negotiation stay identical to every other query.
        let operation = RoutedOperation {
            operation_id: hex::encode(crate::util::random_bytes(16)),
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target: OperationTarget::Session(session.clone()),
            kind: OperationKind::ReadMessageReply,
            payload: OperationPayload::MessageReply {
                submitted: request.submitted_message_id.clone(),
            },
            deadline_ms: 30_000,
        };
        let receipt = self
            .hub
            .dispatch(device, operation)
            .await
            .map_err(hub_error)?;
        if receipt.state != ReceiptState::Confirmed {
            return Err((
                error_code_for(receipt.detail.as_deref()),
                receipt
                    .detail
                    .unwrap_or_else(|| "message reply is unavailable".into()),
            ));
        }
        let value = receipt
            .result
            .ok_or((ErrorCode::Internal, "message reply result missing".into()))?;
        let evidence: crate::types::MessageReplyEvidence = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "message reply result invalid".into()))?;
        let mut committed = None;
        let mut pending_input = Vec::new();
        let state = match evidence {
            crate::types::MessageReplyEvidence::Pending => {
                whalerein_proto::MessageReplyState::MessageReplyPending
            }
            crate::types::MessageReplyEvidence::Committed {
                message_id,
                source_locator,
                ..
            } => {
                committed = Some(whalerein_proto::CommittedMessageRef {
                    session: Some(whalerein_proto::SessionKey {
                        host_id: self.host_id.clone(),
                        session_id: session.as_str().to_string(),
                    }),
                    message_id,
                    source_locator,
                    // Exact history is served from the Hub projection. The
                    // source locator is evidence, but its projection is local.
                    projection_id: WATCH_PROJECTION.into(),
                });
                whalerein_proto::MessageReplyState::MessageReplyCommitted
            }
            crate::types::MessageReplyEvidence::InputRequired { kinds } => {
                pending_input = kinds
                    .into_iter()
                    .map(|kind| {
                        let kind = match kind {
                            crate::types::MessageInputKind::Approval => {
                                whalerein_proto::InputKind::InputApproval
                            }
                            crate::types::MessageInputKind::Question => {
                                whalerein_proto::InputKind::InputQuestion
                            }
                            crate::types::MessageInputKind::Other => {
                                whalerein_proto::InputKind::InputOther
                            }
                        };
                        kind as i32
                    })
                    .collect();
                whalerein_proto::MessageReplyState::MessageReplyInputRequired
            }
            crate::types::MessageReplyEvidence::Uncertain => {
                whalerein_proto::MessageReplyState::MessageReplyUncertain
            }
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::MessageReply(
                whalerein_proto::MessageReply {
                    session_id: request.session_id,
                    submitted_message_id: request.submitted_message_id,
                    state: state as i32,
                    committed,
                    pending_input,
                },
            )),
            ..Default::default()
        })
    }

    pub(crate) fn queue_response(
        &self,
        receipt: &crate::OperationReceipt,
        device: &str,
        session: Option<&PublicSessionId>,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let value = receipt
            .result
            .clone()
            .ok_or((ErrorCode::Internal, "queue result missing".into()))?;
        let snapshot: crate::QueueSnapshot = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "queue result invalid".into()))?;
        let scope = self.attachment_scope(device, session, receipt.instance.as_deref())?;
        let projection = AttachmentProjection {
            seal: &|native| self.seal_attachment(&scope, native),
            cache_key: &|native| {
                crate::transport::attachment_cache::cache_key(&scope.session, native)
            },
        };
        let items = snapshot
            .entries
            .into_iter()
            .map(|entry| {
                let blocks = history_blocks(entry.text, entry.blocks, &projection);
                whalerein_proto::PendingQueueItem {
                    item_id: entry.native_id,
                    placement: match entry.placement {
                        crate::QueuePlacement::Queued => {
                            whalerein_proto::QueuePlacement::Queued as i32
                        }
                        crate::QueuePlacement::Steering => {
                            whalerein_proto::QueuePlacement::Steering as i32
                        }
                        crate::QueuePlacement::Context => {
                            whalerein_proto::QueuePlacement::Context as i32
                        }
                        crate::QueuePlacement::Unspecified => {
                            whalerein_proto::QueuePlacement::Unspecified as i32
                        }
                    },
                    delivery_id: entry.delivery_id.unwrap_or_default(),
                    blocks,
                    actions: entry
                        .actions
                        .into_iter()
                        .map(|action| match action {
                            crate::QueueAction::Edit => whalerein_proto::QueueAction::Edit as i32,
                            crate::QueueAction::Remove => {
                                whalerein_proto::QueueAction::Remove as i32
                            }
                            crate::QueueAction::Promote => {
                                whalerein_proto::QueueAction::Promote as i32
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::PendingQueue(
                whalerein_proto::PendingQueue {
                    session_id: session
                        .map(|id| id.as_str().to_string())
                        .unwrap_or_default(),
                    available: snapshot.available,
                    running: snapshot.running,
                    items,
                },
            )),
            ..Default::default()
        })
    }

    pub(crate) fn attachment_scope(
        &self,
        device: &str,
        session: Option<&PublicSessionId>,
        instance: Option<&str>,
    ) -> Result<crate::transport::attachment_handle::AttachmentScope, (ErrorCode, String)> {
        let authority = self
            .hub
            .authority()
            .ok_or((ErrorCode::Unavailable, "host authority is not ready".into()))?;
        let instance = instance
            .map(str::to_string)
            .or_else(|| {
                let device = DeviceId::parse(device).ok()?;
                self.hub
                    .session_instance(device.as_str(), session?.as_str())
                    .ok()
            })
            .unwrap_or_default();
        Ok(crate::transport::attachment_handle::AttachmentScope {
            host_id: self.host_id.clone(),
            authority: authority.authority.as_str().to_string(),
            instance,
            session: session
                .map(|id| id.as_str().to_string())
                .unwrap_or_default(),
            device: device.to_string(),
        })
    }

    pub(crate) fn seal_attachment(
        &self,
        scope: &crate::transport::attachment_handle::AttachmentScope,
        native: &crate::NativeAttachmentRef,
    ) -> String {
        crate::transport::attachment_handle::seal(
            &self.identity,
            scope,
            native,
            crate::util::now_unix_ms() + self.attachment_ttl_ms,
        )
    }

    pub(crate) fn history_response(
        &self,
        receipt: &crate::OperationReceipt,
        device: &str,
        read: &whalerein_proto::HistoryRead,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let value = receipt
            .result
            .clone()
            .ok_or((ErrorCode::Internal, "history result missing".into()))?;
        let mut page: crate::HistoryPage = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "history result invalid".into()))?;
        if let Some(exact) = &read.exact {
            page.messages
                .retain(|message| message.message_id == exact.message_id);
            if page.messages.is_empty() {
                return Err((ErrorCode::NotFound, "message is not committed".into()));
            }
        }
        let session_id = receipt
            .session
            .as_ref()
            .map(|session| session.as_str().to_string())
            .unwrap_or_default();
        let session = whalerein_proto::SessionKey {
            host_id: self.host_id.clone(),
            session_id,
        };
        let scope = self.attachment_scope(
            device,
            receipt.session.as_ref(),
            receipt.instance.as_deref(),
        )?;
        let projection = AttachmentProjection {
            seal: &|native| self.seal_attachment(&scope, native),
            cache_key: &|native| {
                crate::transport::attachment_cache::cache_key(&scope.session, native)
            },
        };
        let changes = page
            .messages
            .into_iter()
            .map(|message| history_change(message, &projection))
            .collect::<Vec<_>>();
        let continuation = page.next_cursor.map(|cursor| cursor.0);
        let default_end = if changes.is_empty() {
            "history-start"
        } else {
            "history-end"
        };
        let end = continuation
            .as_deref()
            .or(page.head_cursor.as_ref().map(|head| head.0.as_str()))
            .unwrap_or(default_end);
        let cut = page
            .head_cursor
            .as_ref()
            .map_or(end, |head| head.0.as_str());
        if !read.cut_cursor.is_empty() && read.cut_cursor != cut {
            return Err((
                ErrorCode::SnapshotRequired,
                "source history cut changed".into(),
            ));
        }
        let (start, end) = if read.page.is_some() {
            // A reverse page attests the fixed head, and from_cursor is the
            // token for the next older page. Forward snapshots stage instead.
            (continuation.as_deref().unwrap_or("history-start"), cut)
        } else if read.after_cursor.is_empty() {
            ("history-start", end)
        } else {
            (read.after_cursor.as_str(), end)
        };
        let mut response = whalerein_proto::HistoryPage {
            session: Some(session),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: start.into(),
                to_cursor: end.into(),
                batch_id: receipt.operation_id.clone(),
                changes,
                projection_id: WATCH_PROJECTION.into(),
            }),
            cut_cursor: cut.into(),
            complete: page.complete,
            snapshot: read.snapshot,
            continuation: continuation.unwrap_or_default(),
            projection_id: WATCH_PROJECTION.into(),
            source: whalerein_proto::HistorySource::Online as i32,
        };
        if fit_history_page(&mut response, read.max_bytes as usize) {
            return Err((
                ErrorCode::PayloadTooLarge,
                "history page exceeds max_bytes without dropping a message".into(),
            ));
        }
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::HistoryPage(response)),
            ..Default::default()
        })
    }

    pub(crate) fn list_sources(
        &self,
        device: &DeviceId,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let catalog = self.hub.device_sources(device).map_err(hub_error)?;
        // The Hub maintains one authority-scoped catalog generation that
        // advances on every checked-set, checked-incarnation or catalog-visible
        // availability change. A maximum over per-instance generations would
        // stall while another Agent holds a higher, independent generation.
        let generation = catalog.visibility_generation;
        let counts = self.channel_registry.agent_client_counts();
        let instances = catalog
            .instances
            .into_iter()
            .map(|instance| {
                let checked = instance.checked;
                let (availability, status) = if !checked {
                    (SourceAvailability::Disabled as i32, "disabled")
                } else if instance.conflict
                    || matches!(
                        instance.availability,
                        Availability::Conflict | Availability::IdentityUnstable
                    )
                {
                    (SourceAvailability::Unavailable as i32, "unavailable")
                } else {
                    match instance.availability {
                        // A live attached Agent with a partial catalog backfill
                        // is still online; catalog completeness belongs to
                        // ListSessions, not Agent availability.
                        Availability::Online | Availability::Stale => {
                            (SourceAvailability::SourceOnline as i32, "ready")
                        }
                        Availability::Offline => {
                            (SourceAvailability::SourceOffline as i32, "offline")
                        }
                        Availability::Conflict | Availability::IdentityUnstable => {
                            (SourceAvailability::Unavailable as i32, "unavailable")
                        }
                    }
                };
                SourceInstance {
                    clients: if checked && instance.connected {
                        counts.get(&instance.public_id).copied().unwrap_or(0) as u64
                    } else {
                        0
                    },
                    agent_id: instance.public_id,
                    product: instance.product_key,
                    name: instance.label,
                    profile: instance.profile,
                    status: status.into(),
                    conflict: checked && instance.conflict,
                    sessions: if checked { instance.sessions } else { 0 },
                    last_seen_unix_ms: instance.last_seen_unix_ms,
                    current_instance_id: if checked {
                        instance.current_instance_id
                    } else {
                        None
                    },
                    availability,
                    capabilities: Some(source_capabilities(&instance.capabilities)),
                    checked,
                    store_scope: match instance.store {
                        crate::StoreKind::Isolated => "isolated".into(),
                        crate::StoreKind::Shared { .. } => "shared".into(),
                    },
                }
            })
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SourceCatalog(SourceCatalog {
                visibility_generation: generation,
                instances,
                routing_version: ROUTING_VERSION,
            })),
            ..Default::default()
        })
    }

    /// `ListDirectory` — one bounded, canonicalized directory page.
    ///
    /// The paired Device grant is the whole authority: this is a Host OS
    /// capability, not an Agent capability. The scan runs on the blocking pool
    /// because a slow network mount must never stall the relay loop.
    pub(crate) async fn list_directory(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ListDirectory,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        self.hub
            .authorize_host_operation(device, crate::types::Right::Read)
            .map_err(hub_error)?;
        let options = list_directory_options(&request)?;
        let path = crate::remote_fs::expand_path(&request.path);
        let (page, home) = tokio::task::spawn_blocking(move || {
            let home = home_path_string();
            crate::remote_fs::list_directory(&path, &options).map(|page| (page, home))
        })
        .await
        .map_err(|_| (ErrorCode::Internal, "directory listing failed".into()))?
        .map_err(remote_fs_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::DirectoryListing(
                proto_directory_listing(page, home),
            )),
            ..Default::default()
        })
    }

    /// `SearchWorkspaceFiles` — bounded recursive `@` search below one root.
    pub(crate) async fn search_workspace_files(
        &self,
        device: &DeviceId,
        request: whalerein_proto::SearchWorkspaceFiles,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        self.hub
            .authorize_host_operation(device, crate::types::Right::Read)
            .map_err(hub_error)?;
        if request.query.len() > MAX_SEARCH_QUERY_BYTES {
            return Err((
                ErrorCode::InvalidArgument,
                "search query is too long".into(),
            ));
        }
        let options = search_workspace_options(&request);
        let root = crate::remote_fs::expand_path(&request.root_path);
        let query = request.query;
        let page = tokio::task::spawn_blocking(move || {
            crate::remote_fs::search_workspace(&root, &query, &options)
        })
        .await
        .map_err(|_| (ErrorCode::Internal, "workspace search failed".into()))?
        .map_err(remote_fs_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::WorkspaceSearchResult(
                proto_workspace_search_result(page),
            )),
            ..Default::default()
        })
    }

    /// `CreateDirectory` — create one directory segment below a canonical
    /// parent. Mutating the Host filesystem requires the command right.
    pub(crate) async fn create_directory(
        &self,
        device: &DeviceId,
        request: whalerein_proto::CreateDirectory,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        self.hub
            .authorize_host_operation(device, crate::types::Right::Command)
            .map_err(hub_error)?;
        let parent = crate::remote_fs::expand_path(&request.parent_path);
        let name = request.name;
        let created =
            tokio::task::spawn_blocking(move || crate::remote_fs::create_directory(&parent, &name))
                .await
                .map_err(|_| (ErrorCode::Internal, "directory creation failed".into()))?
                .map_err(remote_fs_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::CreateDirectoryResult(
                whalerein_proto::CreateDirectoryResult {
                    canonical_path: path_string(&created),
                },
            )),
            ..Default::default()
        })
    }

    pub(crate) async fn list_sessions(
        &self,
        device: &DeviceId,
        request: ListSessions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        // Omitting `instance_id` aggregates every checked, readable Agent.
        // A named instance must be in the caller's checked catalog: unknown,
        // unshared and unchecked Agents are all `InstanceUnavailable`.
        let selector = request
            .instance_id
            .as_deref()
            .map(str::trim)
            .filter(|id| !id.is_empty());
        let instances = match selector {
            Some(id) => catalog
                .instances
                .into_iter()
                .find(|instance| instance.public_id == id)
                .map(|instance| vec![instance])
                .ok_or((
                    ErrorCode::InstanceUnavailable,
                    "instance unavailable".into(),
                ))?,
            None => {
                if catalog.instances.is_empty() {
                    return Err((ErrorCode::InstanceUnavailable, "no instance".into()));
                }
                catalog.instances
            }
        };
        let needle = request.query.as_deref().unwrap_or("").trim().to_lowercase();
        let cwd_filter = request
            .cwd
            .as_deref()
            .map(str::trim)
            .filter(|cwd| !cwd.is_empty());
        let include_archived = request.include_archived.unwrap_or(false);
        // Keep one page comfortably inside the encrypted WebSocket packet
        // budget. Zero is the contract default of 50.
        let limit = match request.limit {
            0 => 50usize,
            value => (value as usize).clamp(1, 200),
        };

        // Never block on an adapter crawl. A cold inventory fetches exactly one
        // page synchronously so the caller has content; every involved instance
        // is then refreshed in the background (debounced) to backfill the rest.
        let mut involved = Vec::with_capacity(instances.len());
        for instance in &instances {
            if !self
                .hub
                .inventory_present(&instance.public_id)
                .unwrap_or(false)
            {
                let _ = self
                    .hub
                    .refresh_inventory_first_page(&instance.public_id)
                    .await;
            }
            involved.push(instance.public_id.clone());
        }
        let mut entries = Vec::new();
        for instance in &instances {
            let list = match self.hub.sessions(device, &instance.public_id) {
                Ok(list) => list,
                // The checked set can change between the catalog read and this
                // row's read. An Agent that is no longer readable simply
                // contributes no rows instead of failing the whole aggregate.
                Err(crate::HubError::NotChecked)
                | Err(crate::HubError::InstanceNotFound)
                | Err(crate::HubError::InstanceUnavailable) => continue,
                Err(error) => return Err(hub_error(error)),
            };
            let agent_available = matches!(
                list.availability,
                Availability::Online | Availability::Stale
            );
            entries.extend(list.sessions.into_iter().map(|session| SessionListEntry {
                instance_id: instance.public_id.clone(),
                operations: instance.capabilities.clone(),
                agent_available,
                session,
            }));
        }
        self.hub.schedule_inventory_refresh(&involved);

        // `archived_count` and `workspaces` describe the query/cwd-filtered
        // inventory before the archive visibility filter, so the client can
        // offer an accurate toggle and project list.
        let filtered: Vec<SessionListEntry> = entries
            .into_iter()
            .filter(|entry| entry.matches(&needle, cwd_filter))
            .collect();
        let archived_count = filtered
            .iter()
            .filter(|entry| entry.session.archived)
            .count() as u32;
        let workspaces = workspace_summaries(&filtered);

        // Active-first ordering guarantees running/confirmation sessions are on
        // page 1. The id tiebreak makes the order stable across equal clocks.
        let mut pageable: Vec<SessionListEntry> = filtered
            .into_iter()
            .filter(|entry| include_archived || !entry.session.archived)
            .collect();
        pageable.sort_by(|left, right| {
            right
                .active()
                .cmp(&left.active())
                .then_with(|| {
                    right
                        .session
                        .updated_at_unix_ms
                        .cmp(&left.session.updated_at_unix_ms)
                })
                .then_with(|| {
                    left.session
                        .session_id
                        .as_str()
                        .cmp(right.session.session_id.as_str())
                })
        });

        // A cursor is bound to the full filter scope plus the exact ordered
        // inventory it came from. A changed snapshot or different filters is
        // `SnapshotRequired`, never a silently shifted page.
        let scope = session_filter_scope(selector, &needle, cwd_filter, include_archived);
        let inventory = session_page_digest(
            &pageable
                .iter()
                .map(|entry| {
                    (
                        entry.instance_id.as_str(),
                        entry.session.session_id.as_str(),
                    )
                })
                .collect::<Vec<_>>(),
        );
        let start = match request
            .cursor
            .as_deref()
            .filter(|cursor| !cursor.is_empty())
        {
            None => 0,
            Some(cursor) => {
                let Some((cursor_scope, cursor_inventory, last_session)) =
                    decode_session_cursor(cursor)
                else {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session page cursor is stale".into(),
                    ));
                };
                if cursor_scope != scope {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session filters changed between pages".into(),
                    ));
                }
                if cursor_inventory != inventory {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session inventory changed between pages".into(),
                    ));
                }
                let Some(position) = pageable
                    .iter()
                    .position(|entry| entry.session.session_id.as_str() == last_session)
                else {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session page position is stale".into(),
                    ));
                };
                position + 1
            }
        };
        let end = start.saturating_add(limit).min(pageable.len());
        let page = &pageable[start.min(pageable.len())..end];
        let next_cursor = if end < pageable.len() {
            page.last().map(|entry| {
                encode_session_cursor(&scope, &inventory, entry.session.session_id.as_str())
            })
        } else {
            None
        };
        let sessions = page
            .iter()
            .map(|entry| {
                proto_session(
                    &entry.instance_id,
                    &entry.operations,
                    entry.agent_available,
                    entry.session.clone(),
                )
            })
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionList(SessionList {
                sessions,
                next_cursor,
                archived_count,
                workspaces,
            })),
            ..Default::default()
        })
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_limit_answer_deadline(&self, timeout_ms: u64) -> crate::HubResult<()> {
        if !(1..=30_000).contains(&timeout_ms) {
            return Err(crate::HubError::InvalidRequest(
                "invalid fixture answer deadline".into(),
            ));
        }
        self.fixture_answer_limit_ms
            .store(timeout_ms, Ordering::Relaxed);
        Ok(())
    }

    pub(crate) async fn operation(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: request_payload::Payload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let history = match &payload {
            request_payload::Payload::ReadHistory(read) => Some(read.clone()),
            _ => None,
        };
        // Attachments are resolved before admission so a missing, corrupt or
        // unavailable part rejects the whole prompt (fail closed, §8.13) and
        // never reaches the journal as a partial delivery.
        let attachments = match &payload {
            request_payload::Payload::SendMessage(send)
                if !send.uploaded_files.is_empty()
                    || !send.inline_files.is_empty()
                    || !send.remote_refs.is_empty() =>
            {
                Some(send.clone())
            }
            _ => None,
        };
        let operation_id = if request.command_id.is_empty() {
            request.request_id.clone()
        } else {
            request.command_id.clone()
        };
        let (kind, target, mut payload) = map_operation(payload)?;
        let metric_kind = kind.clone();
        let is_queue_list = kind == OperationKind::QueueList;
        let queue_session = match &target {
            OperationTarget::Session(session) => Some(session.clone()),
            _ => None,
        };
        let is_answer = kind == OperationKind::AnswerQuestion;
        let is_models = kind == OperationKind::ListModels;
        let is_composer = kind == OperationKind::ListComposerCommands;
        let is_model_selection = kind == OperationKind::SetModel;
        let is_create = kind == OperationKind::CreateSession;
        let is_fork = kind == OperationKind::Fork;

        let mut pre_resolution_digest: Option<String> = None;
        let mut duplicate_receipt: Option<crate::OperationReceipt> = None;
        if let Some(send) = attachments {
            let digest = send_request_digest(&send);
            // Check the journal before resolving attachments: a retried
            // `session.send` whose relay object expired or whose referenced
            // workspace file moved/changed after delivery must recover its
            // committed receipt instead of failing and causing a duplicate send.
            let lookup = match self
                .hub
                .lookup_journal_duplicate(device, &operation_id, &digest)
            {
                Ok(lookup) => lookup,
                Err(error) => {
                    let mapped = hub_error(error);
                    self.record_operation_outcome(&metric_kind, outcome_for_error_code(mapped.0));
                    return Err(mapped);
                }
            };
            match lookup {
                crate::router::JournalLookup::Exact(existing) => {
                    duplicate_receipt = Some(existing);
                }
                crate::router::JournalLookup::Absent => {
                    self.hub
                        .session_target_for_send(device, &send.session_id)
                        .map_err(hub_error)?;
                    let resolved = self.resolve_send_attachments(&send).await?;
                    let OperationPayload::Deliver {
                        files, remote_refs, ..
                    } = &mut payload
                    else {
                        return Err((ErrorCode::Internal, "send payload shape changed".into()));
                    };
                    *files = resolved.files;
                    *remote_refs = resolved.remote_refs;
                    pre_resolution_digest = Some(digest);
                }
                crate::router::JournalLookup::DigestMismatch {
                    receipt,
                    digest: stored_digest,
                } => {
                    // The stored digest is not this request's pre-resolution
                    // digest. N-1 journaled `operation_digest` over the
                    // resolved `Deliver` payload for attachment sends. Rebuild
                    // that deterministic payload from wire metadata (no relay
                    // fetch, no staging write) and compare: a match recovers
                    // the committed receipt after upgrade without re-resolving
                    // an expired upload, and a proven different digest is a
                    // real payload conflict reported before any side effect.
                    match self
                        .legacy_send_digest(&operation_id, &target, &payload, &send)
                        .await
                    {
                        Some(legacy_digest) if legacy_digest == stored_digest => {
                            duplicate_receipt = Some(receipt);
                        }
                        Some(_) => {
                            let mapped =
                                hub_error(crate::HubError::OperationConflict(operation_id.clone()));
                            self.record_operation_outcome(
                                &metric_kind,
                                outcome_for_error_code(mapped.0),
                            );
                            return Err(mapped);
                        }
                        None => {
                            // The legacy resolved payload cannot be rebuilt
                            // exactly (for example an unresolvable remote
                            // reference). Fall through to normal resolution
                            // and let admission compare the actual resolved
                            // operation digest; only when neither the new nor
                            // the legacy digest matches is it a conflict.
                            self.hub
                                .session_target_for_send(device, &send.session_id)
                                .map_err(hub_error)?;
                            let resolved = self.resolve_send_attachments(&send).await?;
                            let OperationPayload::Deliver {
                                files, remote_refs, ..
                            } = &mut payload
                            else {
                                return Err((
                                    ErrorCode::Internal,
                                    "send payload shape changed".into(),
                                ));
                            };
                            *files = resolved.files;
                            *remote_refs = resolved.remote_refs;
                            pre_resolution_digest = Some(digest);
                        }
                    }
                }
            }
        }
        if duplicate_receipt.is_none() {
            if let Some(read) = &history {
                if !read.snapshot && !read.after_cursor.is_empty() {
                    // Adapter history reads are recent/backward pages, not deltas.
                    // A guessed predecessor would silently bridge a missing range.
                    self.hub
                        .session_instance(device.as_str(), &read.session_id)
                        .map_err(hub_error)?;
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "forward history requires a fresh snapshot".into(),
                    ));
                }
            }
        }
        let receipt = if let Some(receipt) = duplicate_receipt {
            receipt
        } else {
            let operation = RoutedOperation {
                operation_id,
                protocol_version: CURRENT_PROTOCOL_VERSION,
                target,
                kind,
                payload,
                deadline_ms: if is_answer {
                    let deadline = request
                        .expires_at_unix_ms
                        .saturating_sub(crate::util::now_unix_ms())
                        .clamp(1, 30_000) as u64;
                    #[cfg(feature = "test-support")]
                    let deadline =
                        deadline.min(self.fixture_answer_limit_ms.load(Ordering::Relaxed));
                    deadline
                } else {
                    30_000
                },
            };
            match self
                .hub
                .dispatch_with_digest(device, operation, pre_resolution_digest)
                .await
            {
                Ok(receipt) => receipt,
                Err(error) => {
                    let mapped = hub_error(error);
                    self.record_operation_outcome(&metric_kind, outcome_for_error_code(mapped.0));
                    return Err(mapped);
                }
            }
        };
        self.record_operation_outcome(&metric_kind, outcome_for_receipt_state(receipt.state));
        if is_create && receipt.state == ReceiptState::Rejected {
            let reason = match receipt.detail.as_deref() {
                Some("create_workspace_not_found") => Some("WORKSPACE_NOT_FOUND"),
                Some("create_preset_not_found") => Some("PRESET_NOT_FOUND"),
                _ => None,
            };
            if let Some(reason) = reason {
                return Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::LifecycleReceipt(
                        whalerein_proto::LifecycleReceipt {
                            operation: "create".into(),
                            disposition: whalerein_proto::LifecycleDisposition::Failed as i32,
                            operation_id: receipt.operation_id.clone(),
                            phase: "PREFLIGHT".into(),
                            reason_code: reason.into(),
                            retryable: true,
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                });
            }
        }
        if is_fork {
            use whalerein_proto::LifecycleDisposition;
            let incomplete = match receipt.state {
                ReceiptState::Rejected
                    if receipt.detail.as_deref() == Some("source_no_complete_turn") =>
                {
                    Some((LifecycleDisposition::Failed, "SOURCE_NO_COMPLETE_TURN"))
                }
                ReceiptState::Unknown => {
                    Some((LifecycleDisposition::Unknown, "NATIVE_OUTCOME_UNCERTAIN"))
                }
                _ => None,
            };
            if let (Some((disposition, reason)), Some(parent)) =
                (incomplete, queue_session.as_ref())
            {
                // A persisted uncertain result is actionable via its parent.
                // An admitted operation still needs command-result recovery.
                return Ok(fork_lifecycle_response(
                    &receipt.operation_id,
                    disposition,
                    reason,
                    parent.as_str(),
                ));
            }
        }
        match receipt.state {
            ReceiptState::Confirmed => {
                if let Some(session) = queue_session.as_ref() {
                    if let Some(agent) = self.hub.session_agent_id(session) {
                        self.channel_registry.associate_session(
                            &request.channel_id,
                            session.as_str(),
                            agent,
                        );
                    }
                }
                if is_queue_list {
                    return self.queue_response(&receipt, device.as_str(), queue_session.as_ref());
                }
                if let Some(read) = &history {
                    return self.history_response(&receipt, device.as_str(), read);
                }
                if is_answer {
                    if let Some(response) =
                        receipt.result.as_ref().and_then(question::receipt_payload)
                    {
                        return Ok(response);
                    }
                }
                if is_create || is_fork {
                    let operation = if is_fork { "fork" } else { "create" };
                    let mut response = receipt
                        .result
                        .as_ref()
                        .and_then(|result| {
                            lifecycle_response(operation, &receipt.operation_id, result)
                        })
                        .ok_or((ErrorCode::Internal, "missing lifecycle receipt".into()))?;
                    if let Some(response_payload::Payload::LifecycleReceipt(ref mut lifecycle)) =
                        response.payload
                    {
                        if !lifecycle.session_id.is_empty() {
                            if let Ok(summary) =
                                self.lookup_session_summary(device, &lifecycle.session_id)
                            {
                                lifecycle.session = summary;
                            }
                        }
                    }
                    return Ok(response);
                }
                if is_models {
                    let catalog: crate::ModelCatalog = receipt
                        .result
                        .clone()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .unwrap_or_default();
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::ModelCatalog(model_catalog(
                            catalog,
                        ))),
                        ..Default::default()
                    });
                }
                if is_composer {
                    // The adapter confirmed a catalog; a deserialization
                    // failure can only mean the adapter produced a shape the
                    // Host does not understand, so it is an internal failure
                    // rather than a fabricated empty catalog.
                    let commands: Vec<crate::ComposerCommand> = receipt
                        .result
                        .clone()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .ok_or((ErrorCode::Internal, "invalid composer catalog".into()))?;
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::ComposerCommandCatalog(
                            proto_composer_command_catalog(commands),
                        )),
                        ..Default::default()
                    });
                }
                if is_model_selection {
                    if let Some(response) =
                        receipt.result.as_ref().and_then(model_selection_payload)
                    {
                        return Ok(response);
                    }
                }
                let message_id = receipt
                    .result
                    .as_ref()
                    .and_then(|value| value.get("message_id"))
                    .and_then(|value| value.as_str())
                    .filter(|id| !id.is_empty())
                    .map(str::to_owned)
                    .unwrap_or_else(|| receipt.operation_id.clone());
                Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::CommandAccepted(
                        whalerein_proto::CommandAccepted {
                            message_id,
                            delivery_id: receipt.operation_id.clone(),
                        },
                    )),
                    ..Default::default()
                })
            }
            ReceiptState::Rejected | ReceiptState::Denied | ReceiptState::FailedBeforeDispatch => {
                Err((
                    error_code_for(receipt.detail.as_deref()),
                    receipt
                        .detail
                        .unwrap_or_else(|| "operation rejected".into()),
                ))
            }
            ReceiptState::Admitted => Ok(ResponsePayload {
                error_code: ErrorCode::Conflict as i32,
                error_detail: "operation is still in progress".into(),
                ..Default::default()
            }),
            ReceiptState::Unknown => Ok(ResponsePayload {
                error_code: ErrorCode::Unavailable as i32,
                error_detail: "operation outcome is uncertain".into(),
                ..Default::default()
            }),
        }
    }

    /// Digest an N-1 Hub would have journaled for this attachment send once its
    /// attachments were resolved: `operation_digest` over the `Deliver` payload
    /// with deterministic staged-file metadata and canonical remote refs.
    ///
    /// Rebuilt from the wire request without fetching uploads, staging bytes or
    /// touching the relay. Returns `None` when the legacy payload cannot be
    /// reconstructed exactly; the caller then falls back to normal resolution.
    async fn legacy_send_digest(
        &self,
        operation_id: &str,
        target: &crate::OperationTarget,
        payload: &crate::OperationPayload,
        send: &whalerein_proto::SendMessage,
    ) -> Option<String> {
        let crate::OperationPayload::Deliver {
            text, images, mode, ..
        } = payload
        else {
            return None;
        };
        let preview = self.preview_legacy_resolved_attachments(send).await?;
        let operation = crate::RoutedOperation {
            operation_id: operation_id.to_owned(),
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target: target.clone(),
            kind: crate::OperationKind::Send,
            payload: crate::OperationPayload::Deliver {
                text: text.clone(),
                images: images.clone(),
                files: preview.files,
                remote_refs: preview.remote_refs,
                mode: *mode,
            },
            deadline_ms: 30_000,
        };
        crate::router::operation_digest(&operation).ok()
    }
}

/// Deterministic pre-resolution idempotency digest for a `SendMessage` with
/// attachments. Hashing the canonical wire request lets a retried send recover
/// its journaled receipt even after an uploaded relay object expires or a
/// referenced workspace file moves or changes.
fn send_request_digest(send: &whalerein_proto::SendMessage) -> String {
    use sha2::{Digest, Sha256};
    let mut hasher = Sha256::new();
    hasher.update(b"whalerein/hub-send-request/v1");
    hasher.update([0u8]);
    hasher.update(CURRENT_PROTOCOL_VERSION.to_le_bytes());
    hasher.update(send.encode_to_vec());
    hex::encode(hasher.finalize())
}
