use super::*;

/// Device-visible catalog state for one Agent, compared before and after a
/// mutation to decide whether connected clients need a `HostCatalogChanged`.
///
/// `last_seen_unix_ms` is deliberately excluded: an inventory refresh moves it
/// even when nothing else changes, and emitting on that would turn a client's
/// list-reconcile into a refresh loop.
#[derive(Debug, PartialEq, Eq)]
struct CatalogAgentFingerprint {
    checked: bool,
    availability: Availability,
    incarnation: String,
    label: String,
    profile: String,
    store: StoreKind,
    capabilities: Vec<String>,
    connected: bool,
    sessions: Option<SessionList>,
}

/// Map one adapter attach failure to the Hub error that keeps its definite
/// class. `Unsupported` and adapter protocol mismatch carry no source detail
/// and are actionable by the desktop caller; all other attach diagnostics stay
/// a generic adapter failure (showing unsafe-endpoint details to a Device or UI
/// is a product/UX decision, §10).
fn attach_error(error: AdapterError) -> HubError {
    match error {
        AdapterError::Unsupported
        | AdapterError::Rejected(crate::types::RejectCode::Unsupported) => HubError::Unsupported,
        AdapterError::Rejected(crate::types::RejectCode::ProtocolMismatch) => {
            HubError::ProtocolMismatch {
                offered: 0,
                expected: 0,
            }
        }
        other => HubError::Adapter(format!(
            "source could not be attached ({})",
            error_kind(&other)
        )),
    }
}

/// Map one adapter attachment-read failure to the Hub error that preserves its
/// definite class. Transient/infrastructure failures stay retryable instead of
/// presenting as an authorization loss; an oversized source response keeps its
/// deterministic payload class; protocol, input and state rejections keep their
/// own deterministic wire classes rather than looking like authorization loss.
/// Native authorization/scope denials and the pending missing/expired decision
/// keep the existing non-retryable `scope_denied` outcome (§10.5A).
pub(crate) fn attachment_read_error(error: AdapterError) -> HubError {
    use crate::types::RejectCode;
    match error {
        AdapterError::Unsupported => HubError::Unsupported,
        AdapterError::ResponseTooLarge => HubError::SourceResponseTooLarge,
        AdapterError::AttachmentRejected(detail) => HubError::AttachmentRejected(detail),
        AdapterError::Unauthorized => {
            HubError::AttachmentRejected("native authorization failed".into())
        }
        AdapterError::Rejected(code) => match code {
            RejectCode::Unsupported => HubError::Unsupported,
            RejectCode::PayloadTooLarge => HubError::SourceResponseTooLarge,
            RejectCode::ProtocolMismatch => HubError::ProtocolMismatch {
                offered: 0,
                expected: 0,
            },
            RejectCode::InvalidRequest => HubError::InvalidRequest("invalid_request".into()),
            RejectCode::StaleTarget => HubError::StaleTarget,
            RejectCode::Conflict | RejectCode::Busy => HubError::Busy,
            RejectCode::Internal => HubError::Adapter("attachment read failed (rejected)".into()),
            // Authorization loss/scope denial and the pending missing/expired
            // product decision keep the existing non-retryable scope outcome.
            RejectCode::ScopeDenied | RejectCode::Expired | RejectCode::NotFound => {
                HubError::AttachmentRejected(format!("native read rejected ({})", code.wire_code()))
            }
        },
        other => HubError::Adapter(format!("attachment read failed ({})", error_kind(&other))),
    }
}

/// Map one adapter approval-list failure. An unsupported listing and an
/// oversized source response are definite outcomes with their own wire class;
/// other source failures stay retryable internal (source authorization and
/// missing-session classes remain a product/WIRE decision, §10).
fn approval_list_error(error: AdapterError) -> HubError {
    match error {
        AdapterError::Unsupported
        | AdapterError::Rejected(crate::types::RejectCode::Unsupported) => HubError::Unsupported,
        AdapterError::ResponseTooLarge
        | AdapterError::Rejected(crate::types::RejectCode::PayloadTooLarge) => {
            HubError::SourceResponseTooLarge
        }
        other => HubError::Adapter(format!("approval list failed ({})", error_kind(&other))),
    }
}

impl Hub {
    /// Open the Hub with default isolation limits.
    pub fn open(config: HubConfig) -> HubResult<Arc<Self>> {
        Self::open_with_limits(config, IsolationConfig::default())
    }

    /// Open the Hub with explicit isolation limits.
    pub fn open_with_limits(config: HubConfig, limits: IsolationConfig) -> HubResult<Arc<Self>> {
        if config.protocol_version != CURRENT_PROTOCOL_VERSION {
            return Err(HubError::ProtocolMismatch {
                offered: config.protocol_version,
                expected: CURRENT_PROTOCOL_VERSION,
            });
        }
        std::fs::create_dir_all(&config.state_dir)?;
        let state_lock = StateLock::acquire(&config.state_dir)?;
        let store = Arc::new(Store::open(&config.state_dir.join("hub-state.sqlite"))?);
        // A previous process may have stopped between journal admission and
        // recording the native outcome. Reconcile those rows before this Hub
        // can dispatch or answer duplicates, so a later retry reports the
        // uncertain outcome instead of "still in progress" forever.
        store.recover_interrupted_admissions()?;
        let authority = Arc::new(AuthorityManager::new(&config.state_dir));
        let grants = Arc::new(Grants::new(store.clone()));
        let registry = Arc::new(Registry::new(store.clone()));
        let inventory = Arc::new(Inventory::new(store.clone()));
        let isolation = Isolation::new(limits);

        if let Some((stored_authority, stored_mode)) = store.persisted_authority()? {
            let authority_id = crate::types::AuthorityId::parse(stored_authority)
                .map_err(|_| HubError::InvalidRequest("stored authority is invalid".into()))?;
            let mode = match stored_mode.as_str() {
                "standalone" => ServiceMode::Standalone,
                _ => ServiceMode::Cloud,
            };
            authority.activate(authority_id.clone(), mode)?;
            registry.mark_all_offline(&authority_id)?;
        }

        Ok(Arc::new(Self {
            config,
            store,
            authority,
            grants,
            registry,
            inventory,
            isolation,
            adapters: RwLock::new(BTreeMap::new()),
            state_lock: Mutex::new(state_lock),
            authority_changes: tokio::sync::broadcast::channel(1).0,
            closed: AtomicBool::new(false),
            agent_changes: tokio::sync::broadcast::channel(32).0,
            catalog_changes: tokio::sync::broadcast::channel(32).0,
            open_answers: question::OpenAnswers::default(),
            grant_revocations: tokio::sync::watch::channel(()).0,
            inventory_refresh: Mutex::new(BTreeMap::new()),
            transport_startup_cleanup_done: AtomicBool::new(false),
            #[cfg(feature = "test-support")]
            owner_catalog_reads: std::sync::atomic::AtomicUsize::new(0),
        }))
    }

    /// Configuration used by this Hub.
    pub fn config(&self) -> &HubConfig {
        &self.config
    }

    /// Durable operational store shared with the Host transport layer.
    pub(crate) fn store(&self) -> Arc<Store> {
        self.store.clone()
    }

    /// Subscribe to Host-level catalog invalidations (Agent presence or
    /// Session inventory changes).
    pub fn subscribe_catalog_changes(&self) -> tokio::sync::broadcast::Receiver<()> {
        self.catalog_changes.subscribe()
    }

    /// Broadcast a best-effort Host catalog invalidation signal.
    pub(crate) fn notify_catalog_changed(&self) {
        let _ = self.catalog_changes.send(());
    }

    /// Capture the device-visible catalog state for one Agent.
    ///
    /// Best-effort by design: the invalidation is a hint, so a failed snapshot
    /// must never fail an otherwise successful mutation (or turn a completed
    /// write into an error reply). An unavailable snapshot compares as `None`;
    /// a failure on only one side still emits the hint.
    fn catalog_agent_fingerprint(
        &self,
        binding: &AuthorityBinding,
        agent_id: &str,
    ) -> Option<CatalogAgentFingerprint> {
        let Ok(row) = self.registry.instance_row(&binding.authority, agent_id) else {
            return None;
        };
        let live = self
            .registry
            .live_for_row(&binding.authority, &row)
            .ok()
            .flatten();
        let mut capabilities = row
            .capabilities
            .iter()
            .map(|kind| kind.wire_code().to_string())
            .collect::<Vec<_>>();
        if let Some(attached) = live.as_ref() {
            capabilities.extend(attached.features.names().into_iter().map(str::to_string));
        }
        let sessions = if row.checked {
            self.session_list_for(binding, agent_id).ok()
        } else {
            None
        };
        Some(CatalogAgentFingerprint {
            checked: row.checked,
            availability: row.availability,
            incarnation: row.incarnation,
            label: row.label,
            profile: row.profile,
            store: row.store,
            capabilities,
            connected: live.is_some(),
            sessions,
        })
    }

    /// The active authority, if configured.
    pub fn authority(&self) -> Option<AuthorityBinding> {
        self.authority.current()
    }

    /// Select the service authority or switch to a different one.
    ///
    /// Switching clears live handles and per-instance budgets. Durable state
    /// stays namespaced, so switching back restores only that authority's own
    /// checked set and consent.
    pub fn set_authority(
        &self,
        authority: crate::types::AuthorityId,
        mode: ServiceMode,
    ) -> HubResult<AuthorityBinding> {
        self.ensure_open()?;
        let previous = self.authority.current();
        let binding = self.authority.activate(authority, mode)?;
        self.store
            .persist_authority(binding.authority.as_str(), binding.mode)?;
        if previous.as_ref() != Some(&binding) {
            self.registry.clear_live();
            self.isolation.reset();
            // Mark the *replaced* authority offline: its live handles are gone
            // and no watch may still publish its instances as available. Fail
            // every watch even when that durable update fails: an error must
            // not leave a forwarder publishing the old authority.
            let offline = previous
                .as_ref()
                .map(|previous| self.registry.mark_all_offline(&previous.authority))
                .transpose();
            self.open_answers.cancel_where(|_| true);
            let _ = self.authority_changes.send(());
            offline?;
        }
        Ok(binding)
    }

    /// Register one product adapter. Registration is build-time; there is no
    /// dynamic plugin loading.
    pub fn register_adapter(&self, adapter: Arc<dyn AgentAdapter>) -> HubResult<()> {
        self.ensure_open()?;
        let key = adapter.product_key().to_string();
        if key.is_empty() {
            return Err(HubError::InvalidRequest(
                "adapter product key is empty".into(),
            ));
        }
        let mut adapters = self
            .adapters
            .write()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if adapters.contains_key(&key) {
            return Err(HubError::InvalidRequest(
                "an adapter is already registered for this product".into(),
            ));
        }
        adapters.insert(key, adapter);
        Ok(())
    }

    /// Discover installed and running sources. Discovery is read-only and does
    /// not attach, approve or grant anything.
    pub async fn discover(&self) -> HubResult<Vec<DiscoveredSource>> {
        self.ensure_open()?;
        self.authority.require()?;
        let adapters = {
            let guard = self
                .adapters
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.values().cloned().collect::<Vec<_>>()
        };
        let mut found: Vec<DiscoveredSource> = Vec::new();
        let mut failure: Option<String> = None;
        for adapter in adapters {
            let keep_unavailable = adapter.keep_unavailable_candidates();
            match adapter.discover().await {
                Ok(candidates) => {
                    for candidate in candidates {
                        // Live candidates always reach discovery, even when
                        // their install state is `Unsupported`: a running
                        // source can be denied attachment for a repairable
                        // reason (DSH legacy plugin `Conflict`, post-repair
                        // `Restart`, stale running plugin version, missing
                        // ready capability) and Settings needs the row to show
                        // that health and its Repair/Restart action. Only
                        // absent/unavailable non-live candidates stay hidden
                        // for adapters that do not keep setup rows.
                        if !keep_unavailable
                            && !candidate.live
                            && matches!(
                                candidate.install,
                                crate::adapter::InstallState::NotInstalled
                                    | crate::adapter::InstallState::Unsupported
                            )
                        {
                            continue;
                        }
                        let source = DiscoveredSource {
                            product_key: adapter.product_key().to_string(),
                            can_start: adapter.can_start(&candidate),
                            candidate,
                        };
                        if let Some(existing) = found.iter_mut().find(|existing| {
                            existing.product_key == source.product_key
                                && existing.candidate.endpoint.fingerprint
                                    == source.candidate.endpoint.fingerprint
                        }) {
                            if !existing.candidate.live && source.candidate.live {
                                *existing = source;
                            }
                        } else {
                            found.push(source);
                        }
                    }
                }
                Err(error) => failure = Some(error.to_string()),
            }
        }
        if found.is_empty() {
            if let Some(error) = failure {
                return Err(HubError::Adapter(error));
            }
        }
        found.sort_by(|left, right| {
            left.product_key
                .cmp(&right.product_key)
                .then_with(|| left.candidate.label.cmp(&right.candidate.label))
        });
        Ok(found)
    }

    /// Attach one discovered source and register its verified incarnation.
    pub async fn attach(&self, source: &DiscoveredSource) -> HubResult<RegisteredInstance> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        if source.candidate.agent_key.is_empty() {
            return Err(HubError::IdentityUnstable);
        }
        let adapter = {
            let guard = self
                .adapters
                .read()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            guard.get(&source.product_key).cloned()
        };
        let adapter = adapter
            .ok_or_else(|| HubError::Adapter("no adapter is registered for this product".into()))?;
        let attached = adapter
            .attach(&source.candidate)
            .await
            .map_err(attach_error)?;
        self.ensure_open()?;
        if self.authority.require()?.authority != binding.authority {
            return Err(HubError::StaleTarget);
        }
        let previous_agent = self.agent_for_source(source);
        let previous = previous_agent
            .as_deref()
            .and_then(|agent| self.attach_state(agent));
        // Compare the whole device-visible identity, not only availability: a
        // fresh incarnation replacing a live one keeps `Online` while its
        // public instance id and session set change.
        let previous_catalog = match previous_agent.as_deref() {
            Some(agent) => self.catalog_agent_fingerprint(&binding, agent),
            None => None,
        };
        let registered = self
            .registry
            .register(
                &binding.authority,
                &source.product_key,
                adapter.display_name(),
                &source.candidate,
                attached,
            )
            .await?;
        if registered.availability == Availability::Conflict
            && previous != Some(Availability::Conflict)
        {
            let _ = self.agent_changes.send(registered.public_id.clone());
        }
        if previous_catalog != self.catalog_agent_fingerprint(&binding, &registered.public_id) {
            self.notify_catalog_changed();
        }
        Ok(registered)
    }

    /// Look up the owner-local Agent for one discovered profile.
    pub fn agent_for_source(&self, source: &DiscoveredSource) -> Option<String> {
        let binding = self.authority.current()?;
        let candidate = &source.candidate;
        if candidate.agent_key.is_empty() {
            return None;
        }
        self.store
            .agent_by_key(
                binding.authority.as_str(),
                &source.product_key,
                &candidate.agent_key,
            )
            .ok()
            .flatten()
            .or_else(|| {
                self.store
                    .agent_by_key(
                        binding.authority.as_str(),
                        &source.product_key,
                        &format!("legacy:{}", candidate.registration_key),
                    )
                    .ok()
                    .flatten()
            })
            .map(|row| row.public_id)
    }

    pub async fn resolve_agent_conflict(&self, agent_id: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let before = self.catalog_agent_fingerprint(&binding, agent_id);
        self.registry
            .resolve_conflict(&binding.authority, agent_id)
            .await?;
        if before != self.catalog_agent_fingerprint(&binding, agent_id) {
            self.notify_catalog_changed();
        }
        Ok(())
    }

    pub fn has_source_incarnation(&self, agent_id: &str, source: &DiscoveredSource) -> bool {
        self.authority.current().is_some_and(|binding| {
            self.registry
                .has_incarnation(&binding.authority, agent_id, &source.candidate)
        })
    }

    pub fn shared_agent_count(&self) -> HubResult<u64> {
        let binding = self.authority.require()?;
        Ok(self.store.shared_agent_count(binding.authority.as_str())?)
    }

    pub fn session_agent_id(&self, session: &PublicSessionId) -> Option<String> {
        let binding = self.authority.current()?;
        self.store
            .session_by_public(binding.authority.as_str(), session.as_str())
            .ok()
            .flatten()
            .filter(|row| row.active && !row.agent_id.is_empty())
            .map(|row| row.agent_id)
    }

    /// Authorize one Host-level operation that is not scoped to an Agent.
    ///
    /// Remote filesystem browsing and directory creation are capabilities of
    /// the Host OS user, not of any Agent: the authenticated, unrevoked paired
    /// Device grant is the only authority. Reads require the read right, same
    /// as `ListSessions`; creating a directory requires the command right
    /// because it mutates the Host filesystem.
    pub fn authorize_host_operation(
        &self,
        device: &DeviceId,
        right: crate::types::Right,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(right) {
            return Err(HubError::RightDenied);
        }
        Ok(())
    }

    /// Check that a send's session alias exists and is active before the
    /// transport downloads, decrypts and stages its attachments.
    ///
    /// The full admission (capability, incarnation, inventory visibility) still
    /// happens in dispatch. This pre-check only keeps a bogus or revoked
    /// session id from causing relay downloads and disk writes; requiring the
    /// command right keeps it aligned with the `Send` operation.
    pub fn session_target_for_send(&self, device: &DeviceId, session_id: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Command) {
            return Err(HubError::RightDenied);
        }
        let session = self
            .store
            .session_by_public(binding.authority.as_str(), session_id)?
            .ok_or(HubError::SessionNotFound)?;
        if !session.active {
            return Err(HubError::StaleTarget);
        }
        Ok(())
    }

    pub(crate) fn agent_operations(
        &self,
        device: &DeviceId,
        agent_id: &str,
    ) -> HubResult<crate::CapabilitySet> {
        self.ensure_open()?;
        if agent_id.is_empty() {
            return Err(HubError::InvalidRequest("agent_id is required".into()));
        }
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let row = self.registry.instance_row(&binding.authority, agent_id)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        if row.availability == Availability::Conflict {
            return Err(HubError::AgentConflict);
        }
        let attached = self
            .registry
            .live(&binding.authority, agent_id)?
            .ok_or(HubError::Offline)?;
        Ok(attached.capabilities.clone())
    }

    /// Convenience attach for callers that already hold a candidate.
    pub async fn attach_candidate(
        &self,
        product_key: &str,
        candidate: &AgentCandidate,
    ) -> HubResult<RegisteredInstance> {
        self.attach(&DiscoveredSource {
            product_key: product_key.to_string(),
            can_start: false,
            candidate: candidate.clone(),
        })
        .await
    }

    /// Enable or disable owner sharing for one instance.
    pub fn set_checked(&self, instance: &str, checked: bool) -> HubResult<VisibilityGeneration> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let before = self.catalog_agent_fingerprint(&binding, instance);
        let generation = self
            .registry
            .set_checked(&binding.authority, instance, checked)?;
        // Sharing changes catalog membership and, when disabled, retires every
        // active session immediately; devices must learn both.
        if before != self.catalog_agent_fingerprint(&binding, instance) {
            self.notify_catalog_changed();
        }
        Ok(generation)
    }

    /// Grant or withdraw wider-store consent for this authority.
    pub fn set_store_consent(&self, store_id: &str, granted: bool) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry
            .set_store_consent(&binding.authority, store_id, granted)
    }

    pub(crate) fn project_agent(
        &self,
        authority: &crate::types::AuthorityId,
        row: crate::store::InstanceRow,
    ) -> HubResult<CatalogInstance> {
        let mut capabilities = row
            .capabilities
            .iter()
            .map(|kind| kind.wire_code().to_string())
            .collect::<Vec<_>>();
        let live = self.registry.live_for_row(authority, &row)?;
        if let Some(attached) = live.as_ref() {
            capabilities.extend(attached.features.names().into_iter().map(str::to_string));
        }
        let connected = live.is_some();
        let sessions = self
            .inventory
            .visible_sessions(authority.as_str(), &row)?
            .len() as u64;
        Ok(CatalogInstance {
            public_id: row.public_id,
            product_key: row.product_key,
            label: row.label,
            availability: row.availability,
            profile: row.profile,
            conflict: row.availability == Availability::Conflict,
            sessions,
            clients: 0,
            last_seen_unix_ms: row.last_seen_unix_ms,
            current_instance_id: connected.then_some(row.incarnation),
            store: row.store,
            capabilities,
            visibility_generation: row.visibility_generation,
            connected,
            checked: row.checked,
        })
    }

    /// Catalog of checked Agents for an authorized device.
    pub fn catalog(&self, device: &DeviceId) -> HubResult<Catalog> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        // Read the checked rows and the authority generation together. A
        // concurrent checked-set, incarnation or availability commit is either
        // wholly before or wholly after this snapshot, so rows and generation
        // can never come from different commits.
        let (visibility_generation, rows) = self.registry.checked_snapshot(&binding.authority)?;
        let instances = rows
            .into_iter()
            .map(|row| self.project_agent(&binding.authority, row))
            .collect::<HubResult<Vec<_>>>()?;
        let mut eligible = instances
            .iter()
            .filter(|agent| agent.connected)
            .map(|agent| agent.public_id.clone())
            .collect::<Vec<_>>();
        let selection = match eligible.len() {
            0 => CatalogSelection::Unavailable,
            1 => CatalogSelection::Single(eligible.remove(0)),
            _ => CatalogSelection::Multiple,
        };
        Ok(Catalog {
            visibility_generation,
            instances,
            selection,
        })
    }

    /// Full Agent status directory for an authorized device's `ListSources`
    /// view. Checked Agents carry live availability and counts; disabled
    /// (unchecked) Agents expose only identity metadata with zero session
    /// counts or capabilities.
    pub fn device_sources(&self, device: &DeviceId) -> HubResult<Catalog> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let (visibility_generation, rows) = self.registry.all_snapshot(&binding.authority)?;
        let instances = rows
            .into_iter()
            .map(|row| {
                if row.checked {
                    self.project_agent(&binding.authority, row)
                } else {
                    Ok(CatalogInstance {
                        public_id: row.public_id,
                        product_key: row.product_key,
                        label: row.label,
                        profile: row.profile,
                        availability: Availability::Offline,
                        conflict: false,
                        sessions: 0,
                        clients: 0,
                        last_seen_unix_ms: row.last_seen_unix_ms,
                        current_instance_id: None,
                        store: row.store,
                        capabilities: Vec::new(),
                        visibility_generation: row.visibility_generation,
                        connected: false,
                        checked: false,
                    })
                }
            })
            .collect::<HubResult<Vec<_>>>()?;
        let mut eligible = instances
            .iter()
            .filter(|agent| agent.checked && agent.connected)
            .map(|agent| agent.public_id.clone())
            .collect::<Vec<_>>();
        let selection = match eligible.len() {
            0 => CatalogSelection::Unavailable,
            1 => CatalogSelection::Single(eligible.remove(0)),
            _ => CatalogSelection::Multiple,
        };
        Ok(Catalog {
            visibility_generation,
            instances,
            selection,
        })
    }

    /// Local owner projection of every registered instance.
    ///
    /// The Tauri tray is the local owner process, not a paired device. It needs
    /// to render discovery and the shared checked set, including unchecked
    /// instances, without holding a grant. **This projection is local-only**:
    /// it must never be wired to a device request path. Device access always
    /// goes through [`Hub::catalog`], which requires an active grant with read
    /// rights.
    pub fn owner_catalog(&self) -> HubResult<Vec<CatalogInstance>> {
        self.ensure_open()?;
        #[cfg(feature = "test-support")]
        self.owner_catalog_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let binding = self.authority.require()?;
        let mut rows = self.registry.rows(&binding.authority)?;
        rows.sort_by(|left, right| {
            left.label
                .cmp(&right.label)
                .then_with(|| left.public_id.cmp(&right.public_id))
        });
        rows.into_iter()
            .map(|row| self.project_agent(&binding.authority, row))
            .collect()
    }

    /// Test-only: number of `owner_catalog` projections performed so far.
    #[cfg(feature = "test-support")]
    pub fn owner_catalog_reads(&self) -> usize {
        self.owner_catalog_reads
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    pub fn owner_agent_incarnation(
        &self,
        agent_id: &str,
    ) -> HubResult<Option<OwnerAgentIncarnation>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, agent_id)?;
        Ok(row
            .current_endpoint
            .zip(row.started_at_unix_ms)
            .map(|(descriptor, started_at)| {
                let endpoint = self
                    .adapters
                    .read()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .get(&row.product_key)
                    .and_then(|adapter| adapter.endpoint_label())
                    .unwrap_or_else(|| {
                        if descriptor.starts_with("unix:") {
                            "Unix socket"
                        } else if descriptor.starts_with("tcp:") {
                            "TCP endpoint"
                        } else {
                            "Local connector"
                        }
                    });
                OwnerAgentIncarnation {
                    current_instance_id: row.incarnation,
                    endpoint: endpoint.into(),
                    started_at_unix_ms: started_at,
                }
            }))
    }

    pub fn forget_agent(&self, agent_id: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry.forget(&binding.authority, agent_id)
    }

    /// Local owner view of one checked instance's visible sessions.
    ///
    /// Local-only, exactly like [`Hub::owner_catalog`].
    pub fn owner_sessions(&self, instance: &str) -> HubResult<SessionList> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.session_list_for(&binding, instance)
    }

    /// Resolve a native session within one checked owner's source instance.
    ///
    /// Local fixture producers use this after seeding a session through DSH.
    /// The public alias remains tied to the selected runtime incarnation.
    pub fn owner_session_for_native(
        &self,
        instance: &str,
        native_id: &str,
    ) -> HubResult<PublicSessionId> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, instance)?;
        let session = self
            .store()
            .session_by_native(binding.authority.as_str(), &row.registration, native_id)?
            .filter(|session| {
                row.checked && session.active && session.incarnation == row.incarnation
            })
            .ok_or(HubError::SessionNotFound)?;
        Ok(PublicSessionId::from_hex(session.public_id)?)
    }

    /// Display-safe service status for the tray. No secrets or paths.
    pub fn service_status(&self) -> ServiceStatus {
        let binding = self.authority.current();
        ServiceStatus {
            mode: binding.as_ref().map(|binding| binding.mode),
            authority: binding
                .as_ref()
                .map(|binding| binding.authority.as_str().to_string()),
            enrolled: binding.is_some(),
            protocol_version: self.config.protocol_version,
        }
    }

    /// Current availability of one instance for the local tray.
    pub fn attach_state(&self, instance: &str) -> Option<Availability> {
        let binding = self.authority.current()?;
        self.registry
            .instance_row(&binding.authority, instance)
            .ok()
            .map(|row| row.availability)
    }

    /// Scoped session list for one checked instance.
    pub fn sessions(&self, device: &DeviceId, instance: &str) -> HubResult<SessionList> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        self.session_list_for(&binding, instance)
    }

    /// Shared authorization path for attachment opens.
    ///
    /// Both the durable cache lookup and the native materialization path must
    /// prove the same facts: a live attach grant, an active non-stale session,
    /// a checked instance, inventory visibility (including shared-store
    /// consent) and a live adapter registration. Keeping this in one place
    /// prevents a cache hit from bypassing a check that the full path enforces.
    /// Read-only grants must never reach native attachment bytes.
    pub(crate) async fn attachment_target(
        &self,
        device: &DeviceId,
        session_id: &str,
    ) -> HubResult<(
        crate::authority::AuthorityBinding,
        crate::grants::Grant,
        crate::store::InstanceRow,
        crate::store::SessionRow,
        std::sync::Arc<crate::adapter::AttachedInstance>,
    )> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        // Attachment open, pull and close are all `Right::Attach` operations.
        // A read grant only exposes session metadata and history; it must not
        // open a native attachment handle or materialize its bytes.
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let session = self
            .store
            .session_by_public(binding.authority.as_str(), session_id)?
            .ok_or(HubError::SessionNotFound)?;
        if !session.active || session.stale {
            return Err(HubError::StaleTarget);
        }
        let instance = self.instance_for_session(&binding.authority, &session)?;
        if !instance.checked {
            return Err(HubError::NotChecked);
        }
        if !self
            .inventory
            .is_visible(binding.authority.as_str(), &instance, &session)?
        {
            return Err(HubError::ScopeDenied);
        }
        let attached = self
            .registry
            .live(&binding.authority, &instance.public_id)?
            .ok_or(HubError::InstanceUnavailable)?;
        Ok((binding, grant, instance, session, attached))
    }

    /// Public instance that owns one visible session.
    pub fn session_instance(&self, device: &str, session_id: &str) -> HubResult<String> {
        let device = DeviceId::parse(device)?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, &device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        let session = self
            .store
            .session_by_public(binding.authority.as_str(), session_id)?
            .ok_or(HubError::SessionNotFound)?;
        let instance = self.instance_for_session(&binding.authority, &session)?;
        Ok(instance.public_id)
    }

    pub async fn attachment_open(
        &self,
        device: &DeviceId,
        session_id: &str,
        reference: &crate::NativeAttachmentRef,
    ) -> HubResult<AttachmentOpen> {
        let (binding, grant, instance, session, attached) =
            self.attachment_target(device, session_id).await?;
        if !attached
            .connection
            .supports(&crate::types::OperationKind::AttachmentOpen)
        {
            return Err(HubError::Unsupported);
        }
        let opened = attached
            .connection
            .open_attachment(&NativeSessionId(session.native_id.clone()), reference)
            .await
            .map_err(attachment_read_error)?;
        let handle = random_hex(16);
        if let Err(error) = self.store.insert_attachment(
            binding.authority.as_str(),
            &handle,
            &grant.grant_id,
            &instance.registration,
            &instance.incarnation,
            &session.public_id,
            &opened.native_handle,
            instance.visibility_generation,
        ) {
            // The adapter handle is already open. A failed registration leaves
            // no row the reaper or the caller could close, so release the
            // native handle here instead of leaking it until adapter restart.
            let _ = attached
                .connection
                .close_attachment(&opened.native_handle, true)
                .await;
            return Err(error.into());
        }
        Ok(AttachmentOpen {
            handle,
            media_type: opened.media_type,
            name: opened.name,
            size: opened.size,
        })
    }

    pub async fn attachment_pull(
        &self,
        device: &DeviceId,
        handle: &str,
        offset: u64,
        max_bytes: u32,
    ) -> HubResult<AttachmentChunk> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .attachment(binding.authority.as_str(), handle)?
            .ok_or(HubError::AttachmentNotFound)?;
        if row.grant_id != grant.grant_id || !row.open {
            return Err(HubError::ScopeDenied);
        }
        let (_, _, instance, _, attached) =
            self.attachment_target(device, &row.public_session).await?;
        if instance.incarnation != row.incarnation
            || instance.visibility_generation != row.generation
        {
            return Err(HubError::StaleTarget);
        }
        let chunk = attached
            .connection
            .pull_attachment(&row.native_handle, offset, max_bytes)
            .await
            .map_err(attachment_read_error)?;
        Ok(AttachmentChunk {
            data: chunk.data,
            offset: chunk.offset,
            total_size: chunk.total_size,
            final_chunk: chunk.final_chunk,
            sha256: chunk.sha256,
        })
    }

    /// Close one leaked native attachment handle without a device grant.
    ///
    /// This is the maintenance seam for rows that a crash or cancelled task
    /// left open past the attachment TTL. It still requires the same adapter
    /// incarnation that opened the handle before calling the native close, and
    /// always clears the local `open` flag.
    pub(crate) async fn reap_attachment(
        &self,
        authority: &crate::types::AuthorityId,
        handle: &str,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let Some(row) = self.store.attachment(authority.as_str(), handle)? else {
            return Ok(());
        };
        if !row.open {
            return Ok(());
        }
        if let Ok(Some(instance)) = self
            .store
            .instance_by_registration(authority.as_str(), &row.registration)
        {
            if instance.incarnation == row.incarnation {
                if let Ok(Some(attached)) = self.registry.live(authority, &instance.public_id) {
                    let _ = attached
                        .connection
                        .close_attachment(&row.native_handle, true)
                        .await;
                }
            }
        }
        self.store.close_attachment(authority.as_str(), handle)?;
        Ok(())
    }

    pub async fn attachment_close(
        &self,
        device: &DeviceId,
        handle: &str,
        cancel: bool,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Attach) {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .attachment(binding.authority.as_str(), handle)?
            .ok_or(HubError::AttachmentNotFound)?;
        if row.grant_id != grant.grant_id {
            return Err(HubError::ScopeDenied);
        }
        if row.open {
            if let Ok(Some(instance)) = self
                .store
                .instance_by_registration(binding.authority.as_str(), &row.registration)
            {
                if instance.incarnation == row.incarnation {
                    if let Ok(Some(attached)) =
                        self.registry.live(&binding.authority, &instance.public_id)
                    {
                        let _ = attached
                            .connection
                            .close_attachment(&row.native_handle, cancel)
                            .await;
                    }
                }
            }
            self.store
                .close_attachment(binding.authority.as_str(), handle)?;
        }
        Ok(())
    }

    pub(crate) fn instance_for_session(
        &self,
        authority: &crate::types::AuthorityId,
        session: &crate::store::SessionRow,
    ) -> HubResult<crate::store::InstanceRow> {
        self.store
            .instances(authority.as_str())?
            .into_iter()
            .find(|row| row.registration == session.registration)
            .ok_or(HubError::InstanceUnavailable)
    }

    pub(crate) fn session_list_for(
        &self,
        binding: &AuthorityBinding,
        instance: &str,
    ) -> HubResult<SessionList> {
        let row = self.registry.instance_row(&binding.authority, instance)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        // Stale means a live attached Agent whose directory backfill is still
        // incomplete. It is advertised as available, so it keeps the live
        // running/queued/confirmation projection; only a genuinely offline or
        // conflicted Agent masks those fields.
        let online = matches!(row.availability, Availability::Online | Availability::Stale);
        let visible = self
            .inventory
            .visible_sessions(binding.authority.as_str(), &row)?;
        let needing_confirmation = if online {
            self.store
                .sessions_needing_confirmation(binding.authority.as_str())?
        } else {
            std::collections::BTreeSet::new()
        };
        let mut sessions = Vec::with_capacity(visible.len());
        for session in visible {
            sessions.push(VisibleSession {
                session_id: PublicSessionId::from_hex(session.public_id.clone())?,
                title: session.title,
                cwd: session.cwd,
                parent_session_id: session.parent_session_id,
                updated_at_unix_ms: session.updated_at_unix_ms,
                stale: session.stale,
                verified_target: session.verified_target,
                running: online && session.running,
                queued_prompts: if online { session.queued_prompts } else { 0 },
                needs_confirmation: online
                    && (session.needs_confirmation
                        || needing_confirmation.contains(&session.public_id)),
                archived: session.archived,
            });
        }
        Ok(SessionList {
            instance: row.public_id,
            availability: row.availability,
            visibility_generation: row.visibility_generation,
            sessions,
        })
    }

    /// True when this instance already has an inventory at its live generation.
    ///
    /// `ListSessions` uses this to decide between serving the current
    /// projection immediately and synchronously fetching one cold page.
    pub fn inventory_present(&self, instance: &str) -> HubResult<bool> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, instance)?;
        Ok(self.store.inventory_present(
            binding.authority.as_str(),
            &row.registration,
            row.visibility_generation,
        )?)
    }

    /// Fetch and reconcile the inventory of one checked instance.
    ///
    /// A complete final page replaces membership, including empty. A partial
    /// page or timeout keeps the previous membership marked stale. A page
    /// captured before an uncheck or recheck is ignored.
    pub async fn refresh_inventory(&self, instance: &str) -> HubResult<InventoryRefresh> {
        let max_pages = self.isolation.config().max_inventory_pages;
        self.refresh_inventory_pages(instance, max_pages, false, true)
            .await
            .map(|(refresh, _)| refresh)
    }

    /// Fetch only the first inventory page of one checked instance.
    ///
    /// `ListSessions` uses this for a cold inventory: one bounded page is
    /// applied and served, and the remaining pages are backfilled in the
    /// background. A page that is already final replaces membership.
    pub async fn refresh_inventory_first_page(
        &self,
        instance: &str,
    ) -> HubResult<InventoryRefresh> {
        self.refresh_inventory_pages(instance, 1, true, true)
            .await
            .map(|(refresh, _)| refresh)
    }

    /// Reconcile first-page inventory for all checked live instances and emit
    /// `HostCatalogChanged` when any visible session's catalog state (membership,
    /// running phase, queued prompts, archive state, title, updated_at, or
    /// confirmation state) changed.
    ///
    /// Called only while at least one Device channel is connected so idle Hosts
    /// incur zero local polling overhead and unchanged polls emit zero traffic.
    pub async fn reconcile_live_catalog(&self) -> bool {
        if self.ensure_open().is_err() {
            return false;
        }
        let Ok(binding) = self.authority.require() else {
            return false;
        };
        let authority = binding.authority.as_str();
        let Ok(instances) = self.store.instances(authority) else {
            return false;
        };
        let before_confirm = self
            .store
            .sessions_needing_confirmation(authority)
            .unwrap_or_default();
        let mut changed = false;
        for row in instances {
            if !row.checked {
                continue;
            }
            let Ok(Some(attached)) = self.registry.live(&binding.authority, &row.public_id) else {
                continue;
            };
            if !attached.connection.supports(&OperationKind::ListSessions) {
                continue;
            }
            let before = session_catalog_digest(&self.store, authority, &row.registration);
            // The outer detector owns the single catalog notification for this
            // reconciliation tick. Suppress the refresh path's own P-14
            // invalidation and OR its broader device-visible delta into the
            // result, so one state change cannot enqueue two notifications and
            // fields the session digest does not cover (for example cwd or
            // visibility changes) are still reconciled.
            if let Ok((_, visible_changed)) = self
                .refresh_inventory_pages(&row.public_id, 1, true, false)
                .await
            {
                if visible_changed {
                    changed = true;
                }
                let after = session_catalog_digest(&self.store, authority, &row.registration);
                if before != after {
                    changed = true;
                }
            }
        }
        let after_confirm = self
            .store
            .sessions_needing_confirmation(authority)
            .unwrap_or_default();
        if before_confirm != after_confirm {
            changed = true;
        }
        if changed {
            self.notify_catalog_changed();
        }
        changed
    }

    async fn refresh_inventory_pages(
        &self,
        instance: &str,
        max_pages: usize,
        insert_first_page: bool,
        notify_catalog: bool,
    ) -> HubResult<(InventoryRefresh, bool)> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let row = self.registry.instance_row(&binding.authority, instance)?;
        if !row.checked {
            return Err(HubError::NotChecked);
        }
        let attached = self
            .registry
            .live(&binding.authority, instance)?
            .ok_or(HubError::Offline)?;
        if !attached.connection.supports(&OperationKind::ListSessions) {
            return Err(HubError::Unsupported);
        }
        const MAX_CURSOR_RESTARTS: usize = 2;
        let _refresh = self.isolation.try_begin_refresh(instance)?;
        let generation = row.visibility_generation;
        let mut summaries = Vec::new();
        let mut complete = false;
        let mut pages = 0usize;
        let mut cursor_restarts = 0usize;
        let mut cursor: Option<String> = None;
        loop {
            if pages >= max_pages {
                break;
            }
            let call = attached.connection.list_sessions(cursor.clone());
            match tokio::time::timeout(self.isolation.inventory_deadline(), call).await {
                Err(_) => break,
                Ok(Err(AdapterError::Unsupported)) => return Err(HubError::Unsupported),
                Ok(Err(AdapterError::Rejected(RejectCode::StaleTarget)))
                    if cursor.is_some() && cursor_restarts < MAX_CURSOR_RESTARTS =>
                {
                    // A session changed while crawling a multi-page directory.
                    // Restart cleanly from page 1 instead of downgrading a live
                    // Agent to Stale on a transient cursor mismatch.
                    cursor_restarts += 1;
                    summaries.clear();
                    pages = 0;
                    cursor = None;
                }
                Ok(Err(_)) => break,
                Ok(Ok(page)) => {
                    pages += 1;
                    summaries.extend(page.sessions);
                    let finished = page.completeness == crate::types::Completeness::Complete;
                    cursor = page.next_cursor;
                    if finished || cursor.is_none() {
                        complete = finished;
                        break;
                    }
                }
            }
        }
        let page = SessionPage {
            sessions: summaries,
            next_cursor: cursor,
            completeness: if complete {
                crate::types::Completeness::Complete
            } else {
                crate::types::Completeness::Partial
            },
        };
        // Compare the device-visible projection before and after, not the raw
        // page result: a steady-state refresh re-applies the same membership
        // and timestamp, and emitting on that would make a client's reconcile
        // drive another refresh forever. A quiet reconciler refresh still
        // returns this delta for the outer detector to use, but does not notify
        // on its own.
        let before = self.session_list_for(&binding, instance).ok();
        let apply = if insert_first_page && !complete {
            self.inventory
                .apply_first_page(binding.authority.as_str(), &row, generation, &page)?
        } else {
            self.inventory
                .apply_page(binding.authority.as_str(), &row, generation, &page)?
        };
        // Compute availability once and write it once. A complete replacement,
        // or an actually-applied cold first page, proves Online; a rejected
        // page stays Stale and must never promote. The store write still fences
        // on the applied generation, incarnation and checked=1, so an uncheck
        // or recheck in flight cannot be promoted from a stale page.
        let observed = apply.observed_availability(insert_first_page && !complete);
        self.store
            .set_inventory_state(binding.authority.as_str(), &row, observed)?;
        let visible_changed = before != self.session_list_for(&binding, instance).ok();
        if notify_catalog && visible_changed {
            self.notify_catalog_changed();
        }
        Ok((
            InventoryRefresh {
                instance: instance.to_string(),
                replaced_membership: apply.replaced,
                complete: complete && apply.replaced,
                pages,
                reason: apply.reason.to_string(),
            },
            visible_changed,
        ))
    }

    /// Record a live activity transition for one session in the local catalog
    /// and notify subscribers when its cached running or updated_at state changed.
    pub(crate) fn record_session_activity(
        &self,
        public_id: &str,
        running: bool,
        updated_at_unix_ms: Option<i64>,
    ) {
        let Ok(binding) = self.authority.require() else {
            return;
        };
        if self
            .store
            .record_session_activity(
                binding.authority.as_str(),
                public_id,
                running,
                updated_at_unix_ms,
            )
            .unwrap_or(false)
        {
            self.notify_catalog_changed();
        }
    }

    /// Record a live `needs_confirmation` transition for one session in the
    /// local catalog and notify subscribers when it changed.
    pub(crate) fn set_session_needs_confirmation(&self, public_id: &str, needs_confirmation: bool) {
        let Ok(binding) = self.authority.require() else {
            return;
        };
        if self
            .store
            .set_session_needs_confirmation(
                binding.authority.as_str(),
                public_id,
                needs_confirmation,
            )
            .unwrap_or(false)
        {
            self.notify_catalog_changed();
        }
    }

    /// Schedule one debounced background inventory refresh per instance.
    ///
    /// A request that already has inventory is answered from the current
    /// projection; this coalesces a burst of list calls into one adapter crawl
    /// and never holds the Hub alive after the process closes.
    pub fn schedule_inventory_refresh(self: &Arc<Self>, instances: &[String]) {
        const DEBOUNCE: std::time::Duration = std::time::Duration::from_secs(30);
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            return;
        };
        let now = std::time::Instant::now();
        for instance in instances {
            {
                let mut scheduled = self
                    .inventory_refresh
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner());
                if scheduled
                    .get(instance)
                    .is_some_and(|last| now.duration_since(*last) < DEBOUNCE)
                {
                    continue;
                }
                scheduled.insert(instance.clone(), now);
            }
            let weak = Arc::downgrade(self);
            let instance = instance.clone();
            runtime.spawn(async move {
                if let Some(hub) = weak.upgrade() {
                    let _ = hub.refresh_inventory(&instance).await;
                }
            });
        }
    }

    /// Mark one instance unreachable. Membership stays visible but stale.
    pub fn mark_offline(&self, instance: &str) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.registry.mark_offline(&binding.authority, instance)?;
        self.notify_catalog_changed();
        Ok(())
    }

    /// Admit or resume an eligible Cloud device without pairing.
    pub fn admit_cloud_device(
        &self,
        device: &DeviceId,
        key: PublicKeyRef,
        rights: Rights,
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.admit_cloud(&binding, device, key, rights)
    }

    /// Admit a Cloud device proved by an Access-authorized pairing claim.
    pub fn admit_cloud_paired(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.admit_cloud(
            &binding,
            device,
            PublicKeyRef::from_public_key(public_key),
            Rights::FULL,
        )?;
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            &grant.grant_id,
            now_unix_ms(),
        )?;
        Ok(grant)
    }

    /// Admit a device proved by a pairing claim. Access has already consumed
    /// the invitation; this Host owns the resulting grant.
    pub fn admit_paired_device(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    ) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.admit_paired(
            &binding,
            device,
            PublicKeyRef::from_public_key(public_key),
            Rights::FULL,
        )?;
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            &grant.grant_id,
            now_unix_ms(),
        )?;
        Ok(grant)
    }

    /// Stage a synthetic Standalone pairing claim for owner-approval tests.
    ///
    /// Test support only: a real device reaches this state through the Noise
    /// FINISH handshake in the transport router, which this helper bypasses on
    /// purpose so owner-decision consumers (the desktop tray application) can
    /// exercise the commit path end to end.
    #[cfg(feature = "test-support")]
    pub fn stage_test_pairing_claim(
        &self,
        claim_id: &str,
        device: &DeviceId,
        display_name: &str,
        platform: &str,
        expires_at_unix_ms: i64,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let claim = crate::store::presence::StandaloneClaim {
            claim_id: claim_id.to_string(),
            device_id: device.as_str().to_string(),
            public_key: vec![7u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
            auth_hash: vec![0u8; 32],
            finish_hash: vec![0u8; 32],
            token_hash: format!("test-claim-token-{claim_id}"),
            display_name: display_name.to_string(),
            platform: platform.to_string(),
            expires_at: expires_at_unix_ms,
            status: whalerein_proto::PairingClaimStatus::PendingApproval,
            grant_id: String::new(),
            grant_generation: 0,
        };
        if !self
            .store
            .stage_standalone_claim(binding.authority.as_str(), &claim)?
        {
            return Err(HubError::InvalidRequest(
                "test pairing claim is already staged".into(),
            ));
        }
        Ok(())
    }

    /// Read native pending approvals and assign stable public aliases even
    /// when no device is watching the session.
    pub async fn approvals(
        &self,
        device: &DeviceId,
        session: Option<&PublicSessionId>,
    ) -> HubResult<Vec<RoutedApproval>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let authority = binding.authority.as_str();
        let scoped = session
            .map(|id| {
                self.store
                    .session_by_public(authority, id.as_str())?
                    .ok_or(HubError::SessionNotFound)
            })
            .transpose()?;
        let instances = if let Some(scoped) = &scoped {
            let instance = self.instance_for_session(&binding.authority, scoped)?;
            // Partial inventory crawls keep unobserved tail rows active but
            // mark them stale until the next complete crawl; they stay visible
            // in the session list and may still have pending approvals. A
            // genuinely removed/inactive or unauthorized row is rejected by
            // `is_visible`, and a re-attached Agent by the incarnation check.
            if scoped.incarnation != instance.incarnation
                || !self.inventory.is_visible(authority, &instance, scoped)?
            {
                return Err(HubError::ScopeDenied);
            }
            vec![instance]
        } else {
            self.store.instances(authority)?
        };
        let native = scoped
            .as_ref()
            .map(|row| NativeSessionId(row.native_id.clone()));
        let deadline = tokio::time::Instant::now() + self.isolation.deadline(0);
        let mut approvals = BTreeMap::new();
        for instance in instances {
            if !instance.checked || !instance.capabilities.contains(&OperationKind::Approve) {
                continue;
            }
            let connection = match self.registry.fence(
                &binding.authority,
                &instance.public_id,
                &instance.incarnation,
                instance.visibility_generation,
            ) {
                Ok(attached) => attached.connection.clone(),
                // Unscoped aggregation is best-effort per instance: a fence
                // failure for one Agent (offline, conflicted, unchecked or
                // stale generation) must not hide healthy siblings' approvals.
                Err(_) if scoped.is_none() => continue,
                Err(error) => return Err(error),
            };
            let _permit = match self.isolation.try_begin_operation(&instance.public_id) {
                Ok(permit) => permit,
                Err(HubError::Busy) if scoped.is_none() => continue,
                Err(error) => return Err(error),
            };
            // An unscoped read aggregates every shared Agent, so it is
            // best-effort per instance: one hung, broken, or operation-saturated
            // adapter must not hide the other Agents' pending approvals (the
            // phone would show an empty "Host offline" inbox until that Agent
            // recovers). Bound each instance by the inventory deadline under the
            // request's total deadline and skip the offender. A scoped read
            // targets exactly one Agent and keeps its fatal semantics,
            // including a saturated operation budget.
            let instance_deadline = if scoped.is_some() {
                deadline
            } else {
                (tokio::time::Instant::now() + self.isolation.inventory_deadline()).min(deadline)
            };
            let pending = match tokio::time::timeout_at(
                instance_deadline,
                connection.approvals(native.as_ref()),
            )
            .await
            {
                Ok(Ok(pending)) => pending,
                Ok(Err(_)) | Err(_) if scoped.is_none() => continue,
                Ok(Err(error)) => return Err(approval_list_error(error)),
                Err(_) => return Err(HubError::Offline),
            };
            // Authority/grant changes invalidate the whole request. An
            // instance that became unpublishable while its approvals RPC was
            // in flight (unchecked, re-attached or generation-changed) is a
            // per-instance fence failure: skip it in the unscoped aggregate,
            // but keep scoped reads fatal so the caller retries that Agent.
            if self.authority.require()? != binding
                || self.grants.authenticate(&binding, device)?.grant_id != grant.grant_id
            {
                return Err(HubError::StaleTarget);
            }
            if !self.registry.is_publishable(
                authority,
                &instance.public_id,
                &instance.incarnation,
                instance.visibility_generation,
            ) {
                if scoped.is_none() {
                    continue;
                }
                return Err(HubError::StaleTarget);
            }
            for request in pending {
                if native.as_ref().is_some_and(|id| id != &request.session)
                    || request.expires_at_unix_ms <= now_unix_ms()
                {
                    continue;
                }
                let Some(row) = self.store.session_by_native(
                    authority,
                    &instance.registration,
                    &request.session.0,
                )?
                else {
                    continue;
                };
                // The unobserved tail of a partial crawl is stale but still
                // active/authorized; its pending approvals remain materialized.
                // Removed (inactive), re-attached or unauthorized rows still
                // fail visibility/incarnation and are skipped.
                if row.incarnation != instance.incarnation
                    || !self.inventory.is_visible(authority, &instance, &row)?
                {
                    continue;
                }
                // Materializing a pending approval that was never observed on a
                // live watch flips the session's device-visible
                // `needs_confirmation` state. Announce it like the watch path
                // does so other connected session lists refresh; an existing
                // alias (or an already-decided one) changes nothing.
                let newly_pending = self
                    .store
                    .approval_by_native(
                        authority,
                        &instance.registration,
                        &instance.incarnation,
                        &request.native_id,
                    )?
                    .is_none();
                let alias = self.store.alias_approval(
                    authority,
                    &instance.registration,
                    &instance.incarnation,
                    &row.public_id,
                    &request,
                )?;
                // A native resolution records only `outcome`; the alias is no
                // longer pending even if the adapter inventory still lists it.
                if alias.decision.is_none() && alias.outcome.is_none() {
                    if newly_pending {
                        self.notify_catalog_changed();
                    }
                    let approval = routed_approval(alias, instance.public_id.clone())?;
                    approvals.insert(approval.approval_id.clone(), approval);
                }
            }
        }
        let mut rows: Vec<_> = approvals.into_values().collect();
        rows.sort_by_key(|approval| approval.expires_at_unix_ms);
        Ok(rows)
    }

    /// One known approval by public id.
    ///
    /// A stale card stays readable so the client can learn its terminal state;
    /// the wire projection maps an expired or natively resolved alias to
    /// `EXPIRED`/`UNAVAILABLE` instead of `PENDING`.
    pub fn approval(
        &self,
        device: &DeviceId,
        approval_id: &PublicApprovalId,
    ) -> HubResult<RoutedApproval> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .approval_by_public(binding.authority.as_str(), approval_id.as_str())?
            .filter(|row| row.active && !row.retired)
            .ok_or(HubError::ApprovalNotFound)?;
        let instance = self
            .store
            .instances(binding.authority.as_str())?
            .into_iter()
            .find(|instance| instance.registration == row.registration)
            .map(|instance| instance.public_id)
            .unwrap_or_default();
        routed_approval(row, instance)
    }

    /// Durable journal row for one command issued by this device grant.
    pub fn command_result(
        &self,
        device: &DeviceId,
        command_id: &str,
    ) -> HubResult<Option<crate::store::JournalRow>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Read) {
            return Err(HubError::RightDenied);
        }
        Ok(self
            .store
            .journal_entry(binding.authority.as_str(), &grant.grant_id, command_id)?
            .filter(|row| crate::types::durable_result_kind(&row.kind)))
    }

    /// Pending question facts for one device, optionally scoped to a session.
    pub fn questions(
        &self,
        device: &DeviceId,
        session: Option<&PublicSessionId>,
    ) -> HubResult<Vec<RoutedQuestion>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let instances = self.store.instances(binding.authority.as_str())?;
        let rows = self.store.questions_for_session(
            binding.authority.as_str(),
            session.map(PublicSessionId::as_str),
        )?;
        let now = crate::util::now_unix_ms();
        rows.into_iter()
            // The alias row outlives a native resolution or a Hub answer.
            // Only a question that is still pending, unexpired and unanswered
            // is a pending fact for this view; a resolved alias must not read
            // back as open and answerable.
            .filter(|row| !row.answered && row.outcome.is_none() && row.expires_at_unix_ms > now)
            .map(|row| {
                let instance = instances
                    .iter()
                    .find(|instance| instance.registration == row.registration)
                    .map(|instance| instance.public_id.clone())
                    .unwrap_or_default();
                routed_question(row, instance)
            })
            .collect()
    }

    /// One pending question by public id.
    pub fn question(
        &self,
        device: &DeviceId,
        question_id: &PublicQuestionId,
    ) -> HubResult<RoutedQuestion> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self.grants.authenticate(&binding, device)?;
        if !grant.rights.allows(crate::types::Right::Approve)
            && !grant.rights.allows(crate::types::Right::Read)
        {
            return Err(HubError::RightDenied);
        }
        let row = self
            .store
            .question_by_public(binding.authority.as_str(), question_id.as_str())?
            .filter(|row| {
                row.active
                    && !row.retired
                    && !row.answered
                    && row.outcome.is_none()
                    && row.expires_at_unix_ms > crate::util::now_unix_ms()
            })
            .ok_or(HubError::QuestionNotFound)?;
        let instance = self
            .store
            .instances(binding.authority.as_str())?
            .into_iter()
            .find(|instance| instance.registration == row.registration)
            .map(|instance| instance.public_id)
            .unwrap_or_default();
        routed_question(row, instance)
    }

    /// Resume a stored grant after proving the device key.
    pub fn resume_grant(&self, device: &DeviceId, key: PublicKeyRef) -> HubResult<Grant> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        self.grants.resume(&binding, device, key)
    }

    /// Register the exact hybrid public key for an active device grant. The
    /// key must hash to the grant's stored reference; a mismatch fails closed.
    pub fn register_transport_peer(
        &self,
        device: &DeviceId,
        public_key: &[u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
        grant_id: &str,
    ) -> HubResult<()> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let grant = self
            .grants
            .find(&binding, device)?
            .ok_or(HubError::Unauthorized)?;
        if grant.grant_id != grant_id {
            return Err(HubError::Unauthorized);
        }
        if PublicKeyRef::from_public_key(public_key) != grant.public_key {
            return Err(HubError::RecoveryRequired);
        }
        self.store.upsert_transport_peer(
            binding.authority.as_str(),
            device.as_str(),
            public_key,
            grant_id,
            now_unix_ms(),
        )?;
        Ok(())
    }

    /// Resolve the hybrid key and grant bound to one device, if both are live.
    pub fn transport_peer(
        &self,
        device: &DeviceId,
    ) -> HubResult<Option<([u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN], String)>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let Some((bytes, grant_id)) = self
            .store
            .transport_peer(binding.authority.as_str(), device.as_str())?
        else {
            return Ok(None);
        };
        let Some(grant) = self.grants.find(&binding, device)? else {
            return Ok(None);
        };
        if grant.revoked || grant.grant_id != grant_id {
            return Ok(None);
        }
        let key: [u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN] =
            bytes.try_into().map_err(|_| {
                HubError::InvalidRequest("stored transport key has the wrong length".into())
            })?;
        Ok(Some((key, grant_id)))
    }

    /// Revoke one device grant.
    pub fn revoke_grant(&self, grant_id: &str, reason: &str) -> HubResult<bool> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        let revoked = self.grants.revoke(&binding, grant_id, reason)?;
        if revoked {
            self.notify_grant_revocation();
            self.open_answers.cancel_where(|key| key.grant == grant_id);
            if let Some(grant) = self
                .store
                .grant_by_id(binding.authority.as_str(), grant_id)?
            {
                self.store
                    .delete_transport_peer(binding.authority.as_str(), &grant.device_id)?;
            }
        }
        Ok(revoked)
    }

    /// Recover the original outcome of one operation, scoped to its device.
    pub fn recover(
        &self,
        device: &DeviceId,
        operation_id: &str,
    ) -> HubResult<Option<OperationReceipt>> {
        self.ensure_open()?;
        let binding = self.authority.require()?;
        if operation_id.is_empty() {
            return Err(HubError::InvalidRequest("operation id is empty".into()));
        }
        let row = self.store.recover_journal(
            binding.authority.as_str(),
            device.as_str(),
            operation_id,
        )?;
        Ok(row
            .as_ref()
            .filter(|row| crate::types::durable_result_kind(&row.kind))
            .map(receipt_from_journal))
    }
}

/// Deterministic digest of one instance's visible session catalog state so the
/// active-client reconciler only broadcasts `HostCatalogChanged` on real deltas.
fn session_catalog_digest(store: &Store, authority: &str, registration: &str) -> [u8; 32] {
    use sha2::Digest as _;
    let mut rows = store
        .sessions_for_instance(authority, registration)
        .unwrap_or_default();
    rows.sort_by(|a, b| a.public_id.cmp(&b.public_id));
    let mut hasher = sha2::Sha256::new();
    for row in rows {
        if !row.active {
            continue;
        }
        hasher.update(row.public_id.as_bytes());
        hasher.update([0]);
        hasher.update([
            row.stale as u8,
            row.running as u8,
            row.archived as u8,
            row.needs_confirmation as u8,
        ]);
        hasher.update(row.queued_prompts.to_le_bytes());
        hasher.update(row.updated_at_unix_ms.to_le_bytes());
        hasher.update(row.title.as_bytes());
        hasher.update([0xff]);
    }
    hasher.finalize().into()
}
