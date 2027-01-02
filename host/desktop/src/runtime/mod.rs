//! App-owned Hub runtime composition.
//!
//! One [`Runtime`] owns every handle that outlives a single tray command: the
//! Hub, the relay router, the diagnostic ring, metrics, the loopback health
//! server and the source supervisor. Tauri commands only read projections of
//! this runtime; they never parse relay details or reconcile sources
//! themselves.
//!
//! [`RuntimeSnapshot`] is the single status surface. A command may project it
//! for an existing window, but no command assembles cloud, source, channel,
//! watch or build status from independent fields.

pub(crate) mod standalone_journey;
mod supervisor;
mod transport;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::atomic::{AtomicBool, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use tokio::sync::watch;
use whalerein_hub::cloud::RelayCredential;
use whalerein_hub::observe::health::{HealthProbe, HealthServer};
use whalerein_hub::observe::logging::{self, LogFields, LoggingConfig, LoggingGuard};
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::{Diagnostics, ErrorLayer};
use whalerein_hub::runtime::{
    channel_counts_by_source, host_source_status, process_started_at_unix_ms, source_state,
    watch_counts_by_source, BuildInfo, CloudState, CloudStatus, RecentError, RuntimeSnapshot,
    SourceStatus,
};
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws;
use whalerein_hub::{AuthorityId, CatalogInstance, Hub, ServiceMode};

use crate::service::StandaloneServerConfig;

use self::supervisor::SourceSupervisor;

/// Process-wide logging guard. The subsystem is installed exactly once; a
/// second `Runtime` in the same process (tests, embedded use) reuses it.
static LOGGING_GUARD: std::sync::OnceLock<Option<LoggingGuard>> = std::sync::OnceLock::new();

/// Install structured logging beside the Hub state directory.
fn install_logging(hub: &Hub) {
    LOGGING_GUARD.get_or_init(|| {
        let config = LoggingConfig::new(hub.config().state_dir.join("logs"));
        match logging::init(&config) {
            Ok(guard) => Some(guard),
            Err(logging::LoggingError::AlreadyInitialized) => None,
            Err(error) => {
                // No subscriber exists yet, so this one bootstrap failure is
                // the only thing that can use stderr directly.
                eprintln!("Hub logging could not be installed: {error}");
                None
            }
        }
    });
}

pub(crate) use transport::resolve_host_id;

/// The explicitly selected Host service, independent of the Hub's
/// local-state authority binding (which uses a Standalone placeholder while
/// Cloud validates or is signed out).
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum SelectedService {
    Cloud,
    Standalone,
}

/// Selected service plus whether a Cloud validation/enrollment is in flight.
///
/// With no composed relay, a selected Cloud service reports `Connecting` while
/// `cloud_pending` and `Stopped` once the outcome is known; `Disabled` is
/// reserved for a Hub that never selected Cloud. A selected Standalone service
/// likewise reports Cloud `Disabled`.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct ServiceSelection {
    service: Option<SelectedService>,
    cloud_pending: bool,
}

impl ServiceSelection {
    pub(crate) fn cloud(pending: bool) -> Self {
        Self {
            service: Some(SelectedService::Cloud),
            cloud_pending: pending,
        }
    }

    pub(crate) fn standalone() -> Self {
        Self {
            service: Some(SelectedService::Standalone),
            cloud_pending: false,
        }
    }
}

/// Process-wide runtime. Construct it once during app setup.
pub(crate) struct Runtime {
    hub: Arc<Hub>,
    installation_id: Mutex<String>,
    relay: Mutex<Relay>,
    /// Explicit service selection for status projection and readiness.
    /// Authority bindings on the Hub are not a reliable selection signal.
    selection: Mutex<ServiceSelection>,
    transition: tokio::sync::Mutex<()>,
    stopped: AtomicBool,
    identity: Arc<HostIdentity>,
    diagnostics: Arc<Diagnostics>,
    metrics: Arc<HubMetrics>,
    supervisor: SourceSupervisor,
    started_at_unix_ms: i64,
    startup_error: Mutex<Option<String>>,
    health: Mutex<Option<HealthServer>>,
}

#[derive(Default)]
struct Relay {
    router: Option<Arc<HostRouter>>,
    shutdown: Option<watch::Sender<bool>>,
    task: Option<tokio::task::JoinHandle<()>>,
    rejected: Arc<AtomicBool>,
}

impl Relay {
    fn stop(&self) {
        if let Some(sender) = &self.shutdown {
            let _ = sender.send(true);
        }
        if let Some(router) = &self.router {
            router.note_transport_stopped();
        }
    }
}

impl Runtime {
    /// Start the runtime from an initialized Hub.
    ///
    /// This is called from the Tauri setup hook, which is synchronous; the
    /// health listener and the supervisor need the one Tauri-managed Tokio
    /// runtime, so the async constructor is driven by [`tauri::async_runtime`].
    pub(crate) fn start(
        hub: Arc<Hub>,
        identity: Arc<HostIdentity>,
        cloud: Option<RelayCredential>,
        installation_id: &str,
        standalone: Option<&StandaloneServerConfig>,
        selection: ServiceSelection,
    ) -> Arc<Self> {
        // One subscriber owns stderr and the daily file for the process
        // lifetime. It must be installed before the runtime emits anything.
        install_logging(&hub);
        let runtime = tauri::async_runtime::block_on(Self::start_async(
            hub,
            identity,
            cloud,
            installation_id,
            standalone,
            selection,
        ));
        logging::info(LogFields::new("runtime", "started"), "Hub runtime started");
        runtime
    }

    /// Async constructor shared by startup and tests.
    pub(crate) async fn start_async(
        hub: Arc<Hub>,
        identity: Arc<HostIdentity>,
        cloud: Option<RelayCredential>,
        installation_id: &str,
        standalone: Option<&StandaloneServerConfig>,
        selection: ServiceSelection,
    ) -> Arc<Self> {
        let diagnostics = Arc::new(Diagnostics::new());
        let metrics = Arc::new(HubMetrics::new());
        let supervisor = SourceSupervisor::start(
            Arc::clone(&hub),
            Arc::clone(&diagnostics),
            Arc::clone(&metrics),
        );
        // A composed relay proves which service is selected. Only an idle
        // start (no relay parameters) needs the caller's explicit selection.
        let selection = if cloud.is_some() {
            ServiceSelection::cloud(false)
        } else if standalone.is_some() {
            ServiceSelection::standalone()
        } else {
            selection
        };
        let runtime = Arc::new(Self {
            hub,
            installation_id: Mutex::new(installation_id.to_string()),
            relay: Mutex::new(Relay::default()),
            selection: Mutex::new(selection),
            transition: tokio::sync::Mutex::new(()),
            stopped: AtomicBool::new(false),
            identity,
            diagnostics,
            metrics,
            supervisor,
            started_at_unix_ms: process_started_at_unix_ms(),
            startup_error: Mutex::new(None),
            health: Mutex::new(None),
        });
        let _ = runtime.start_relay(cloud.as_ref(), standalone, installation_id);

        // The diagnostic listener is started exactly once, before any window
        // can ask for its address. A failure is reported through the snapshot
        // instead of taking the tray down.
        let probe: Arc<dyn HealthProbe> = Arc::new(RuntimeProbe {
            runtime: Arc::downgrade(&runtime),
        });
        match HealthServer::start(probe, Arc::clone(&runtime.metrics)).await {
            Ok(server) => {
                *runtime
                    .health
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(server);
            }
            Err(error) => runtime.record_error(
                "diagnostics_server_failed",
                ErrorLayer::Health,
                format!("the loopback diagnostics server could not start: {error}"),
            ),
        }
        runtime
    }

    /// Build one relay transport without disturbing the live relay.
    ///
    /// Composition may fail (for example, an unusable credential, an unreadable
    /// relay CA or an unwritable route-generation counter). Callers that need
    /// to keep serving the current route validate with this before fencing it.
    fn compose_relay(
        &self,
        cloud: Option<&RelayCredential>,
        standalone: Option<&StandaloneServerConfig>,
        installation_id: &str,
    ) -> transport::TransportStart {
        transport::start(
            &self.hub,
            &self.identity,
            cloud,
            standalone,
            installation_id,
            &self.diagnostics,
            &self.metrics,
        )
    }

    /// Install a composed relay and fence the previous one.
    fn install_relay(
        self: &Arc<Self>,
        transport: transport::TransportStart,
        cloud: Option<&RelayCredential>,
        installation_id: &str,
    ) -> Result<(), String> {
        let mut relay = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if self.stopped.load(Ordering::Acquire) {
            return Err("The Hub is shutting down.".to_string());
        }
        *self
            .startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = transport.error.clone();
        if let Some(router) = &transport.router {
            self.metrics
                .set_attachment_metrics(router.attachment_metrics());
        }
        let rejected = Arc::new(AtomicBool::new(false));
        let task = match (
            transport.router.clone(),
            transport.config,
            transport.receiver,
        ) {
            (Some(router), Some(config), Some(receiver)) => {
                let weak = Arc::downgrade(self);
                let rejected = Arc::clone(&rejected);
                if let Some(cloud_cred) = cloud.cloned() {
                    let monitor_weak = Arc::downgrade(self);
                    let monitor_router = Arc::clone(&router);
                    let monitor_shutdown = receiver.clone();
                    let monitor_install_id = installation_id.to_string();
                    tokio::spawn(async move {
                        run_idle_route_monitor(
                            monitor_weak,
                            monitor_router,
                            cloud_cred,
                            monitor_install_id,
                            monitor_shutdown,
                        )
                        .await;
                    });
                }
                Some(tokio::spawn(async move {
                    let result = ws::run(router.clone(), config, receiver).await;
                    router.note_transport_stopped();
                    if let Some(runtime) = weak.upgrade() {
                        match result {
                            Err(ws::WsError::CredentialRejected) => {
                                rejected.store(true, Ordering::Release);
                            }
                            Err(_) => runtime.record_error(
                                "transport_stopped",
                                ErrorLayer::Transport,
                                "the relay transport stopped; check the relay settings and credentials",
                            ),
                            Ok(()) => (),
                        }
                    }
                }))
            }
            _ => None,
        };
        *relay = Relay {
            router: transport.router,
            shutdown: transport.shutdown,
            task,
            rejected,
        };
        if let Some(error) = transport.error {
            self.record_error(
                "transport_configuration_failed",
                ErrorLayer::Transport,
                error.clone(),
            );
            return Err(error);
        }
        Ok(())
    }

    fn start_relay(
        self: &Arc<Self>,
        cloud: Option<&RelayCredential>,
        standalone: Option<&StandaloneServerConfig>,
        installation_id: &str,
    ) -> Result<(), String> {
        let transport = self.compose_relay(cloud, standalone, installation_id);
        self.install_relay(transport, cloud, installation_id)
    }

    /// Fence the previous WebSocket connection before exposing a replacement.
    /// The Hub, source supervisor and diagnostics keep their process lifetime.
    pub(crate) async fn reconfigure(
        self: &Arc<Self>,
        installation_id: &str,
        cloud: Option<&RelayCredential>,
        standalone: Option<&StandaloneServerConfig>,
    ) -> Result<(), String> {
        let (authority, mode) = match cloud {
            Some(credential) => (
                AuthorityId::parse(credential.authority()),
                ServiceMode::Cloud,
            ),
            None => (
                AuthorityId::standalone(
                    standalone
                        .map(|server| server.authority_id.as_str())
                        .filter(|id| !id.trim().is_empty())
                        .unwrap_or(installation_id),
                ),
                ServiceMode::Standalone,
            ),
        };
        let authority = authority.map_err(|error| error.to_string())?;
        // A composed relay names the selected service. An idle reconfigure
        // (`None, None`) leaves the explicit selection to its caller: sign-out
        // and session expiry keep Cloud selected, Standalone disconnect keeps
        // Standalone selected, and a mode switch sets its target explicitly.
        let selection = match (cloud.is_some(), standalone.is_some()) {
            (true, _) => Some(ServiceSelection::cloud(false)),
            (false, true) => Some(ServiceSelection::standalone()),
            (false, false) => None,
        };
        let _transition = self.transition.lock().await;
        let mut old = {
            let mut relay = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *relay)
        };
        old.stop();
        if let Some(mut task) = old.task.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        if self.stopped.load(Ordering::Acquire) {
            return Err("The Hub is shutting down.".to_string());
        }
        *self
            .installation_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = installation_id.to_string();
        self.hub
            .set_authority(authority, mode)
            .map_err(|error| error.to_string())?;
        if let Some(selection) = selection {
            self.select_service(selection);
        }
        self.wake_supervisor();
        self.start_relay(cloud, standalone, installation_id)
    }

    /// Apply a Cloud route migration without disturbing the live relay when the
    /// replacement cannot be composed.
    ///
    /// The idle route monitor uses this instead of [`Self::reconfigure`] so a
    /// credential or local configuration that cannot compose leaves the current
    /// route, authority and persisted credential untouched. The transport is
    /// composed before the old relay is fenced, and the authority is validated
    /// before anything is changed.
    ///
    /// `expected_router` is the router this migration was observed on. A mode
    /// switch, relay edit, sign-out or newer Cloud route replaces the router
    /// under the transition gate; if that happened while the monitor was in
    /// flight, this stale migration is refused instead of writing Cloud
    /// authority and restarting a relay after the owner left Cloud.
    pub(crate) async fn switch_cloud_route(
        self: &Arc<Self>,
        installation_id: &str,
        expected_router: &Arc<HostRouter>,
        credential: &RelayCredential,
    ) -> Result<(), String> {
        let authority =
            AuthorityId::parse(credential.authority()).map_err(|error| error.to_string())?;
        let _transition = self.transition.lock().await;
        if self.stopped.load(Ordering::Acquire) {
            return Err("The Hub is shutting down.".to_string());
        }
        let still_current = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .router
            .as_ref()
            .is_some_and(|router| Arc::ptr_eq(router, expected_router));
        if !still_current {
            return Err("the Cloud route changed before the migration was applied".to_string());
        }
        // Compose the replacement before fencing the current relay. A failure
        // here must not stop the route that is still serving clients.
        let transport = self.compose_relay(Some(credential), None, installation_id);
        if let Some(error) = transport.error.clone() {
            self.record_error(
                "transport_configuration_failed",
                ErrorLayer::Transport,
                error.clone(),
            );
            return Err(error);
        }
        let mut old = {
            let mut relay = self
                .relay
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            std::mem::take(&mut *relay)
        };
        old.stop();
        if let Some(mut task) = old.task.take() {
            if tokio::time::timeout(std::time::Duration::from_secs(2), &mut task)
                .await
                .is_err()
            {
                task.abort();
                let _ = task.await;
            }
        }
        if self.stopped.load(Ordering::Acquire) {
            return Err("The Hub is shutting down.".to_string());
        }
        *self
            .installation_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = installation_id.to_string();
        self.hub
            .set_authority(authority, ServiceMode::Cloud)
            .map_err(|error| error.to_string())?;
        self.select_service(ServiceSelection::cloud(false));
        self.wake_supervisor();
        self.install_relay(transport, Some(credential), installation_id)
    }

    /// Replace the explicit service selection used for status and readiness.
    pub(crate) fn select_service(&self, selection: ServiceSelection) {
        *self
            .selection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = selection;
    }

    /// The explicitly selected service, or `None` when only an authority was
    /// bound and no selection was recorded.
    pub(crate) fn selected_service(&self) -> Option<SelectedService> {
        self.selection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .service
    }

    /// Mark an authenticated Cloud validation/enrollment as in flight so a
    /// signed-in launch or post-login trace reports `Connecting`, not
    /// `Disabled` or `Stopped`, until the outcome is known.
    pub(crate) fn mark_cloud_pending(&self) {
        self.select_service(ServiceSelection::cloud(true));
    }

    /// Record that the in-flight Cloud operation settled. Cloud stays the
    /// selected service; without a relay it now reports `Stopped` (signed out,
    /// expired, or failed) rather than a pending connection. Returns whether
    /// the projected selection changed.
    pub(crate) fn finish_cloud_sync(&self) -> bool {
        let mut selection = self
            .selection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let settled = ServiceSelection::cloud(false);
        let changed = *selection != settled;
        *selection = settled;
        changed
    }

    pub(crate) fn installation_id(&self) -> String {
        self.installation_id
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub(crate) fn credential_rejected(&self) -> bool {
        self.relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .rejected
            .load(Ordering::Acquire)
    }

    pub(crate) fn hub(&self) -> Arc<Hub> {
        Arc::clone(&self.hub)
    }

    /// Update the Host directory metadata reported on the next `HostReady`.
    ///
    /// The relay loop republishes `HostReady` within its bounded summary window,
    /// so a rename reaches the Access directory without reconnecting.
    pub(crate) fn set_host_directory(&self, display_name: &str, os_family: &str) {
        let router = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .router
            .clone();
        if let Some(router) = router {
            // Never publish more than the 64-byte directory budget, even if a
            // caller still carries a longer owner-typed name. Boundary
            // whitespace is trimmed here like HostReady does, so the stored
            // directory value is already the value peers receive.
            router.set_host_directory(crate::service::enroll_display_name(display_name), os_family);
        }
    }

    pub(crate) fn identity(&self) -> Arc<HostIdentity> {
        Arc::clone(&self.identity)
    }

    pub(crate) fn startup_error(&self) -> Option<String> {
        self.startup_error
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Ask the runtime-owned supervisor to reconcile immediately.
    pub(crate) fn wake_supervisor(&self) {
        self.supervisor.wake();
    }

    /// Record one display-safe diagnostic error.
    pub(crate) fn record_error(
        &self,
        code: impl Into<String>,
        layer: ErrorLayer,
        message: impl Into<String>,
    ) {
        self.diagnostics
            .record_error(code, layer, None::<String>, message);
        self.metrics.record_error();
        self.metrics
            .set_recent_errors(self.diagnostics.len() as u64);
    }

    /// Most recent Cloud or relay failure, already redacted by the ring.
    ///
    /// The relay transport records failures on the Transport layer, so a filter
    /// restricted to Cloud would leave the owner-facing Cloud notice empty.
    fn latest_cloud_error(&self) -> Option<RecentError> {
        self.diagnostics
            .recent()
            .into_iter()
            .find(|error| matches!(error.layer, ErrorLayer::Cloud | ErrorLayer::Transport))
    }

    /// Address of the loopback diagnostics listener, when it started.
    pub(crate) fn diagnostics_addr(&self) -> Option<SocketAddr> {
        self.health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map(HealthServer::local_addr)
    }

    /// Display-safe diagnostics endpoint for the Advanced section only.
    pub(crate) fn diagnostics_endpoint(&self) -> Option<String> {
        self.diagnostics_addr().map(|address| address.to_string())
    }

    /// Build the canonical status surface from the handles owned here.
    pub(crate) fn router(&self) -> Result<Arc<HostRouter>, String> {
        self.relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .router
            .clone()
            .ok_or_else(|| "The Host relay is unavailable.".to_string())
    }

    /// Hold the relay transition gate so tests can pause a mode switch or relay
    /// edit after it cleared the pairing epoch and before it reconfigures the
    /// runtime.
    #[cfg(test)]
    pub(crate) async fn hold_transition_for_test(&self) -> tokio::sync::MutexGuard<'_, ()> {
        self.transition.lock().await
    }

    pub(crate) fn snapshot(&self) -> RuntimeSnapshot {
        self.snapshot_with_catalog(None)
    }

    /// Build the canonical status surface, reusing an owner catalog already
    /// projected for this read when the caller built one. `None` keeps the
    /// standalone projection used by the `runtime_snapshot` command and
    /// diagnostics.
    pub(crate) fn snapshot_with_catalog(
        &self,
        catalog: Option<&[CatalogInstance]>,
    ) -> RuntimeSnapshot {
        let service = self.hub.service_status();
        let router = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .router
            .clone();
        let selection = *self
            .selection
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let cloud = match router.as_ref() {
            Some(router) => router.cloud_status(),
            None => {
                // No relay router means the transport could not be composed yet.
                // A Hub that selected Cloud reports Connecting while the
                // initial/in-flight validation is pending and Stopped once its
                // outcome is known; never Disabled, which is reserved for a Hub
                // that never selected Cloud at all. The placeholder Standalone
                // authority used for local state must not mask that selection.
                let cloud_selected = match selection.service {
                    Some(SelectedService::Cloud) => true,
                    Some(SelectedService::Standalone) => false,
                    None => service.mode == Some(ServiceMode::Cloud),
                };
                CloudStatus {
                    state: if cloud_selected {
                        if selection.cloud_pending {
                            CloudState::Connecting
                        } else {
                            CloudState::Stopped
                        }
                    } else {
                        CloudState::Disabled
                    },
                    authority: service.authority.clone(),
                    reconnects: self.metrics.cloud_reconnects(),
                    last_ready_unix_ms: self.metrics.cloud_last_ready_unix_ms(),
                    // A Standalone Hub has no Cloud status to explain; its
                    // transport errors remain in the recent-errors list.
                    last_error: if cloud_selected {
                        self.latest_cloud_error()
                    } else {
                        None
                    },
                }
            }
        };
        let (channels, watches) = router
            .as_ref()
            .map(|router| router.channel_summaries())
            .unwrap_or_default();
        let channel_counts = channel_counts_by_source(&channels);
        let watch_counts = watch_counts_by_source(&watches);
        let mut sources: Vec<SourceStatus> = match catalog {
            Some(catalog) => catalog
                .iter()
                .cloned()
                .map(|instance| source_status(instance, &channel_counts, &watch_counts))
                .collect(),
            None => self
                .hub
                .owner_catalog()
                .map(|catalog| {
                    catalog
                        .into_iter()
                        .map(|instance| source_status(instance, &channel_counts, &watch_counts))
                        .collect()
                })
                .unwrap_or_default(),
        };
        if let Some(host) = host_source_status(&channels, &watches) {
            sources.push(host);
        }

        // Gauges are refreshed by `/metrics` from this snapshot on every
        // scrape. Building a snapshot (including `/debug/state`) never mutates
        // the metrics surface.
        RuntimeSnapshot::new(
            BuildInfo::current(),
            cloud,
            sources,
            channels,
            watches,
            self.diagnostics.recent(),
        )
        .with_started_at(self.started_at_unix_ms)
    }

    /// Stop transport, supervisor and diagnostics, then close the Hub.
    pub(crate) fn shutdown(&self) {
        let _ = self.begin_shutdown();
        self.finish_shutdown();
    }

    /// Graceful variant used by the interactive quit path.
    ///
    /// The WebSocket task publishes the route-closing advertisement and the WebSocket
    /// `DISCONNECT` before it returns. Waiting for that task (bounded) keeps
    /// the Hub open long enough for the event loop to flush those writes, then
    /// closes the Hub and the loopback diagnostics listener.
    pub(crate) async fn shutdown_gracefully(&self) {
        if let Some(task) = self.begin_shutdown() {
            let _ = tokio::time::timeout(Duration::from_secs(3), task).await;
        }
        self.finish_shutdown();
    }

    fn begin_shutdown(&self) -> Option<tokio::task::JoinHandle<()>> {
        self.supervisor.stop();
        self.stopped.store(true, Ordering::Release);
        let mut relay = self
            .relay
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        relay.stop();
        relay.task.take()
    }

    fn finish_shutdown(&self) {
        if let Some(server) = self
            .health
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take()
        {
            drop(server);
        }
        self.hub.close();
    }
}

/// Map one registered catalog row to the display-safe snapshot shape.
fn source_status(
    instance: CatalogInstance,
    channel_counts: &HashMap<String, usize>,
    watch_counts: &HashMap<String, usize>,
) -> SourceStatus {
    let channels = channel_counts
        .get(instance.product_key.as_str())
        .copied()
        .unwrap_or(0);
    let watches = watch_counts
        .get(instance.product_key.as_str())
        .copied()
        .unwrap_or(0);
    SourceStatus {
        agent_id: Some(instance.public_id),
        profile: instance.profile,
        status: instance.availability,
        conflict: instance.conflict,
        sessions: instance.sessions,
        clients: instance.clients,
        last_seen_unix_ms: instance.last_seen_unix_ms,
        product: instance.product_key,
        label: instance.label,
        state: source_state(instance.connected, instance.availability),
        channels,
        watches,
        // The catalog has no attach timestamp and diagnostics are not keyed by
        // source, so these stay absent rather than being fabricated.
        last_attached_unix_ms: None,
        last_error: None,
    }
}

/// Readiness probe backed by the runtime without keeping it alive.
struct RuntimeProbe {
    runtime: Weak<Runtime>,
}

impl HealthProbe for RuntimeProbe {
    fn store_writable(&self) -> bool {
        // `Hub::is_closed` is the Hub's local store/state probe: it proves the
        // single-writer SQLite state is still open without opening a second
        // connection on every readiness scrape. It cannot detect a full disk or
        // a read-only filesystem; a real write probe is not available from Hub.
        self.runtime
            .upgrade()
            .is_some_and(|runtime| !runtime.hub.is_closed())
    }

    fn cloud_ready(&self) -> bool {
        self.runtime.upgrade().is_some_and(|runtime| {
            runtime
                .router()
                .is_ok_and(|router| router.cloud_status().state == CloudState::Ready)
        })
    }

    fn standalone_ready(&self) -> bool {
        self.runtime.upgrade().is_some_and(|runtime| {
            // Readiness means this Hub can accept work for an explicitly
            // selected Standalone service through a composed relay. The
            // placeholder Standalone authority bound for local state on a
            // signed-out Cloud Hub, or a profile whose relay composition
            // failed, has no such relay and is not ready.
            runtime.selected_service() == Some(SelectedService::Standalone)
                && runtime.router().is_ok_and(|router| {
                    router.is_standalone_selected()
                        && runtime.hub().service_status().mode == Some(ServiceMode::Standalone)
                })
        })
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        self.runtime
            .upgrade()
            .map(|runtime| runtime.snapshot())
            .unwrap_or_default()
    }
}

/// Timing knobs for [`run_idle_route_monitor`]. Production keeps the fixed
/// cadence below; tests shorten it so one or more idle checks run promptly.
#[derive(Clone, Copy)]
struct IdleRouteTiming {
    initial_delay: Duration,
    check_interval: Duration,
}

const IDLE_ROUTE_TIMING: IdleRouteTiming = IdleRouteTiming {
    initial_delay: Duration::from_secs(30),
    check_interval: Duration::from_secs(600),
};

/// Periodically checks with Central while this Cloud-connected Hub has zero
/// connected clients, migrating smoothly to a better Access node if Central
/// recommends a switch. Exits immediately when `shutdown` becomes `true`.
async fn run_idle_route_monitor(
    weak: std::sync::Weak<Runtime>,
    router: Arc<HostRouter>,
    credential: RelayCredential,
    installation_id: String,
    shutdown: watch::Receiver<bool>,
) {
    let idle_router = Arc::clone(&router);
    run_idle_route_monitor_with(
        weak,
        router,
        credential,
        installation_id,
        shutdown,
        IDLE_ROUTE_TIMING,
        move || idle_router.connected_client_count() == 0,
    )
    .await;
}

/// [`run_idle_route_monitor`] with injectable timing and an idle predicate.
/// The predicate always derives from the router in production; tests use it to
/// model a client connecting between the probe and the switch decision.
async fn run_idle_route_monitor_with<I>(
    weak: std::sync::Weak<Runtime>,
    router: Arc<HostRouter>,
    credential: RelayCredential,
    installation_id: String,
    mut shutdown: watch::Receiver<bool>,
    timing: IdleRouteTiming,
    mut is_idle: I,
) where
    I: FnMut() -> bool,
{
    let mut cached_candidates: Vec<whalerein_hub::cloud::CandidateNode> = Vec::new();
    let mut cached_client: Option<whalerein_hub::cloud::CloudEnrollment> = None;
    let disconnect_notify = router.disconnect_notifier();
    let mut first = true;
    loop {
        let wait = if first {
            first = false;
            timing.initial_delay
        } else {
            timing.check_interval
        };
        tokio::select! {
            _ = shutdown.changed() => {
                if *shutdown.borrow() {
                    return;
                }
            }
            _ = disconnect_notify.notified() => {}
            _ = tokio::time::sleep(wait) => {}
        }
        if *shutdown.borrow() {
            return;
        }
        if !is_idle() {
            continue;
        }
        let Some(runtime) = weak.upgrade() else {
            return;
        };
        if runtime.stopped.load(Ordering::Acquire) {
            return;
        }
        let client = match cached_client.as_ref() {
            Some(existing) => existing,
            None => {
                let allow_loopback = credential.issuer.starts_with("http://");
                let ca_pem = if allow_loopback {
                    std::env::var_os("WHALEREIN_HUB_WS_CA").and_then(|p| std::fs::read(p).ok())
                } else {
                    None
                };
                let Ok(built) = whalerein_hub::cloud::CloudEnrollment::new(
                    whalerein_hub::cloud::CloudEnrollmentConfig {
                        api_origin: credential.issuer.clone(),
                        host_id: installation_id.clone(),
                        display_name: String::new(),
                        service: credential.service.clone(),
                        environment: credential.environment.clone(),
                        allow_loopback,
                        ca_pem,
                    },
                    (*runtime.identity()).clone(),
                ) else {
                    return;
                };
                cached_client.insert(built)
            }
        };
        let candidates = if cached_candidates.is_empty() {
            match client.fetch_candidates_with_proof().await {
                Ok(list) => list,
                Err(_) => continue,
            }
        } else {
            cached_candidates.clone()
        };
        if candidates.is_empty() {
            continue;
        }
        let probes = client.probe_candidates(&candidates).await;
        if probes.is_empty() {
            // Clear stale cached candidates so the next check fetches a fresh
            // list from Central instead of re-probing retired nodes forever.
            cached_candidates.clear();
            continue;
        }
        if *shutdown.borrow() || !is_idle() {
            continue;
        }
        let recent_disconnects = router.recent_disconnect_count();
        match client
            .check_route(
                &credential.access_origin,
                &credential.workspace_id,
                0,
                recent_disconnects,
                &probes,
            )
            .await
        {
            Ok(whalerein_hub::cloud::RouteCheckDecision::Stay { candidates, .. }) => {
                if !candidates.is_empty() {
                    cached_candidates = candidates;
                }
            }
            Ok(whalerein_hub::cloud::RouteCheckDecision::Switch {
                credential: next, ..
            }) => {
                // Re-check idle condition right before switching so an active
                // client that just connected is never interrupted.
                if *shutdown.borrow() || !is_idle() {
                    continue;
                }
                // Validate and apply the migrated route before writing it to
                // disk. If the replacement cannot compose, the current relay
                // keeps serving and no unusable credential is persisted for
                // the next startup.
                if runtime
                    .switch_cloud_route(&installation_id, &router, &next)
                    .await
                    .is_err()
                {
                    // A failed switch normally leaves the old router serving.
                    // Retry on the next check instead of abandoning route
                    // migration for the rest of the process lifetime. Stop
                    // when shutdown won or another transition replaced the
                    // router (for example a mode switch or newer route).
                    let router_still_live = runtime
                        .router()
                        .is_ok_and(|live| Arc::ptr_eq(&live, &router));
                    if *shutdown.borrow()
                        || runtime.stopped.load(Ordering::Acquire)
                        || !router_still_live
                    {
                        return;
                    }
                    continue;
                }
                // Persist the migrated credential so a Desktop restart does not
                // reconnect to the old (possibly drained or evicted) node.
                if let Some(data_dir) = runtime.hub.config().state_dir.parent() {
                    if crate::service::save_credential_for_env_name(
                        data_dir,
                        &next.environment,
                        &next,
                    )
                    .is_err()
                    {
                        runtime.record_error(
                            "cloud_route_credential_not_saved",
                            ErrorLayer::Store,
                            "the migrated Cloud route credential could not be saved; restart may reuse the previous node",
                        );
                    }
                }
                return;
            }
            Err(_) => {}
        }
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use std::time::{Duration, Instant};

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use whalerein_hub::runtime::ErrorLayer;
    use whalerein_hub::{AuthorityId, HubConfig};

    use super::*;

    type SeenCloudRequests = Arc<Mutex<Vec<(String, Vec<u8>)>>>;

    struct TempState(PathBuf);

    impl TempState {
        fn new() -> Self {
            let path = std::env::temp_dir().join(format!(
                "whalerein-hub-app-runtime-{}-{}",
                std::process::id(),
                hex::encode(whalerein_hub::util::random_bytes(8))
            ));
            std::fs::create_dir_all(&path).unwrap();
            Self(path)
        }

        fn path(&self) -> &Path {
            &self.0
        }
    }

    impl Drop for TempState {
        fn drop(&mut self) {
            let _ = std::fs::remove_dir_all(&self.0);
        }
    }

    static METRICS_ENV_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    async fn test_runtime(state: &TempState) -> Arc<Runtime> {
        let _metrics_guard = METRICS_ENV_LOCK.lock().await;
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::standalone("runtime-test").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            None,
            "runtime-test",
            None,
            ServiceSelection::standalone(),
        )
        .await
    }

    async fn test_cloud_runtime(state: &TempState, relay: SocketAddr) -> Arc<Runtime> {
        let _metrics_guard = METRICS_ENV_LOCK.lock().await;
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::cloud("ws", "local").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            Some(test_credential(relay)),
            "runtime-test",
            None,
            ServiceSelection::cloud(false),
        )
        .await
    }

    fn test_credential(relay: SocketAddr) -> RelayCredential {
        RelayCredential {
            ws_url: format!("ws://{relay}"),
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node".to_string(),
            incarnation: "1".to_string(),
            // Thirty-two zero bytes in URL-safe base64.
            authority_public_key: "A".repeat(43),
            access_origin: "https://access.example".to_string(),
            issuer: "https://cloud.example".to_string(),
            workspace_id: "ws".to_string(),
            region: "local".to_string(),
            service: "service".to_string(),
            environment: "local".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        }
    }

    /// A WebSocket server that accepts the TCP connection but never answers WebSocket, so the
    /// transport stays in one connection attempt for the duration of a test.
    async fn stalled_ws() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback WebSocket listener");
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        (address, task)
    }

    /// A relay that completes the WebSocket upgrade and reports each binary
    /// message the Host publishes. The first publish is readiness; the first
    /// publish after the gate opens is the graceful route close.
    async fn closing_ws() -> (
        SocketAddr,
        tokio::task::JoinHandle<()>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::oneshot::Receiver<()>,
        tokio::sync::watch::Sender<bool>,
    ) {
        use futures_util::{SinkExt, StreamExt};
        use tokio_tungstenite::tungstenite::Message;

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback relay listener");
        let address = listener.local_addr().unwrap();
        let (ready_tx, ready_rx) = tokio::sync::oneshot::channel();
        let mut ready_tx = Some(ready_tx);
        let (closing_tx, closing_rx) = tokio::sync::oneshot::channel();
        let (gate_tx, mut gate_rx) = tokio::sync::watch::channel(false);
        let task = tokio::spawn(async move {
            let Ok((socket, _)) = listener.accept().await else {
                return;
            };
            let Ok(mut websocket) = tokio_tungstenite::accept_hdr_async(
                socket,
                #[allow(clippy::result_large_err)]
                |_request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    response.headers_mut().insert(
                        "Sec-WebSocket-Protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            "whalerein.v1",
                        ),
                    );
                    Ok(response)
                },
            )
            .await
            else {
                return;
            };
            let mut ready = false;
            loop {
                let Some(Ok(message)) = websocket.next().await else {
                    return;
                };
                match message {
                    Message::Binary(frame) => {
                        let publish = frame.get(1).copied() == Some(3);
                        if let Some(ack) = control_ack(&frame) {
                            let _ = websocket.send(Message::Binary(ack.into())).await;
                            if !publish {
                                continue;
                            }
                        }
                        if !publish {
                            continue;
                        }
                        let gated = *gate_rx.borrow_and_update();
                        if !ready {
                            ready = true;
                            if let Some(tx) = ready_tx.take() {
                                let _ = tx.send(());
                            }
                        } else if gated {
                            let _ = closing_tx.send(());
                            return;
                        }
                    }
                    Message::Ping(payload) => {
                        let _ = websocket.send(Message::Pong(payload)).await;
                    }
                    Message::Close(_) => return,
                    _ => {}
                }
            }
        });
        (address, task, ready_rx, closing_rx, gate_tx)
    }

    /// Acknowledge one control frame (SUBSCRIBE, UNSUBSCRIBE or PUBLISH) with
    /// the frame envelope the transport expects: same message id, channel
    /// correlation and a zero error code.
    fn control_ack(frame: &[u8]) -> Option<Vec<u8>> {
        const HEADER: usize = 32;
        if frame.len() < HEADER + 4 || frame[0] != 1 {
            return None;
        }
        let kind = frame[1];
        if !matches!(kind, 1..=3) {
            return None;
        }
        let message_id = u64::from_be_bytes(frame[4..12].try_into().ok()?);
        let channel_len = u16::from_be_bytes(frame[HEADER..HEADER + 2].try_into().ok()?) as usize;
        if frame.len() < HEADER + 2 + channel_len + 2 {
            return None;
        }
        let channel = &frame[HEADER + 2..HEADER + 2 + channel_len];
        let mut ack = Vec::with_capacity(HEADER + 2 + channel.len() + 2 + 4);
        ack.push(1);
        ack.push(5);
        ack.extend_from_slice(&[0, 0]);
        ack.extend_from_slice(&message_id.to_be_bytes());
        ack.extend_from_slice(&0u64.to_be_bytes());
        ack.extend_from_slice(&0u64.to_be_bytes());
        ack.extend_from_slice(&0u32.to_be_bytes());
        // The transport acknowledges a control request by repeating its
        // channel in the correlation field.
        ack.extend_from_slice(&0u16.to_be_bytes());
        ack.extend_from_slice(&(channel.len() as u16).to_be_bytes());
        ack.extend_from_slice(channel);
        ack.extend_from_slice(&0u32.to_be_bytes());
        Some(ack)
    }

    #[tokio::test]
    async fn graceful_quit_is_bounded_when_the_ws_never_answers_connect() {
        let state = TempState::new();
        let (relay, server) = stalled_ws().await;
        let runtime = test_cloud_runtime(&state, relay).await;
        tokio::time::timeout(Duration::from_secs(5), runtime.shutdown_gracefully())
            .await
            .expect("quit must not hang on a WebSocket server that never completes CONNECT");
        assert!(runtime.hub().is_closed());
        server.abort();
    }

    #[tokio::test]
    async fn graceful_quit_path_flushes_route_close_before_hub_close() {
        let state = TempState::new();
        let (relay, ws_task, ready, closing, gate) = closing_ws().await;
        let runtime = test_cloud_runtime(&state, relay).await;
        tokio::time::timeout(Duration::from_secs(5), ready)
            .await
            .expect("the Host must publish its initial readiness")
            .expect("the WebSocket fixture stays alive");
        // Let the immediate post-connect presence summary arrive while the
        // gate is still closed; the only publish after the gate is the
        // graceful route close.
        tokio::time::sleep(Duration::from_millis(100)).await;
        gate.send(true).unwrap();
        runtime.shutdown_gracefully().await;
        assert!(runtime.hub().is_closed());
        tokio::time::timeout(Duration::from_secs(2), closing)
            .await
            .expect("graceful quit must flush the route close")
            .expect("the WebSocket fixture stays alive");
        ws_task.abort();
    }

    #[tokio::test]
    async fn reconfigure_replaces_transport_without_restarting_runtime() {
        let directory = TempState::new();
        let runtime = test_runtime(&directory).await;
        let hub = runtime.hub();
        let diagnostics = runtime.diagnostics_addr();
        let (relay, server) = stalled_ws().await;
        let credential = test_credential(relay);
        let expected = AuthorityId::parse(credential.authority()).unwrap();

        runtime
            .reconfigure("runtime-test", Some(&credential), None)
            .await
            .unwrap();
        let cloud = runtime.router().unwrap();
        assert_eq!(hub.authority().unwrap().authority, expected);
        assert_eq!(hub.authority().unwrap().mode, ServiceMode::Cloud);

        let profile = crate::test_support::standalone_profile(&format!(
            "ws://{}:{}/v1/ws",
            relay.ip(),
            relay.port()
        ));
        runtime
            .reconfigure("runtime-test", None, Some(&profile))
            .await
            .unwrap();
        let standalone = runtime.router().unwrap();
        assert!(!Arc::ptr_eq(&cloud, &standalone));
        assert_eq!(cloud.cloud_status().state, CloudState::Disabled);
        assert_eq!(hub.authority().unwrap().mode, ServiceMode::Standalone);
        assert!(Arc::ptr_eq(&hub, &runtime.hub()));
        assert_eq!(runtime.diagnostics_addr(), diagnostics);

        runtime
            .reconfigure("runtime-test", None, None)
            .await
            .unwrap();
        assert!(runtime.router().is_err());
        assert_eq!(runtime.snapshot().cloud.state, CloudState::Disabled);
        runtime.shutdown();
        server.abort();
    }

    #[tokio::test]
    async fn rejected_cloud_relay_credential_requests_recovery() {
        let directory = TempState::new();
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let fixture = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut request = Vec::new();
                    let mut buffer = [0u8; 512];
                    // Read the upgrade request head, then refuse it before the
                    // handshake completes.
                    while !request.windows(4).any(|window| window == b"\r\n\r\n") {
                        let Ok(received) = stream.read(&mut buffer).await else {
                            return;
                        };
                        if received == 0 {
                            return;
                        }
                        request.extend_from_slice(&buffer[..received]);
                    }
                    let _ = stream
                        .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
                        .await;
                });
            }
        });
        let runtime = test_cloud_runtime(&directory, address).await;
        tokio::time::timeout(Duration::from_secs(10), async {
            while !runtime.credential_rejected() {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("Cloud runtime must surface the relay credential rejection");
        fixture.abort();
        assert_eq!(runtime.snapshot().cloud.state, CloudState::Stopped);
        runtime.shutdown();
    }

    #[tokio::test]
    async fn runtime_installs_observability_handles_into_the_router() {
        let state = TempState::new();
        let (relay, ws_task) = stalled_ws().await;
        let runtime = test_cloud_runtime(&state, relay).await;
        let router = runtime
            .router()
            .expect("a Cloud runtime owns a relay router");

        // Credentials and a route alone do not prove a live WebSocket connection.
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Connecting);
        assert_eq!(snapshot.cloud.last_ready_unix_ms, None);
        // The WebSocket loop calls this only after the upgrade and readiness handshake.
        router.note_cloud_ready();
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Ready);
        assert!(snapshot.cloud.last_ready_unix_ms.is_some());
        assert_eq!(
            router.cloud_status().last_ready_unix_ms,
            snapshot.cloud.last_ready_unix_ms
        );

        // The app runtime and the router read the same reconnect counter.
        runtime.metrics.record_cloud_reconnect();
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.reconnects, 1);
        assert_eq!(router.cloud_status().reconnects, 1);

        // A router-recorded error lands in the runtime ring and the loopback
        // diagnostics surface, which reads the same canonical snapshot.
        router.record_transport_error(
            "transport_connection_failed",
            "the relay connection failed; retrying",
        );
        let snapshot = runtime.snapshot();
        assert!(snapshot
            .recent_errors
            .iter()
            .any(|error| error.code == "transport_connection_failed"));
        let address = runtime.diagnostics_addr().expect("diagnostics listener");
        let (status, body) = fetch(
            address,
            "GET /debug/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("transport_connection_failed"));

        // One metrics surface carries both the Hub counters and the
        // attachment families owned by the transport router.
        let (status, body) = fetch(
            address,
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(
            body.contains("whalerein_hub_attachment_flights 0"),
            "{body}"
        );
        assert!(body.contains("whalerein_hub_operations_total{"), "{body}");

        runtime.shutdown();
        ws_task.abort();
    }

    #[tokio::test]
    async fn readiness_waits_for_the_relay_connection_not_just_credentials() {
        let state = TempState::new();
        let (relay, ws_task) = stalled_ws().await;
        let runtime = test_cloud_runtime(&state, relay).await;
        let router = runtime
            .router()
            .expect("a Cloud runtime owns a relay router");
        let address = runtime.diagnostics_addr().expect("diagnostics listener");

        // A valid Cloud credential selected an authority and installed a route
        // proof, but the WebSocket handshake never completed.
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Connecting);
        assert_eq!(snapshot.cloud.last_ready_unix_ms, None);
        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("\"cloud_ready\":false"), "{body}");

        // Only the transport's post-handshake transition makes it ready.
        router.note_cloud_ready();
        assert_eq!(runtime.snapshot().cloud.state, CloudState::Ready);
        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"cloud_ready\":true"), "{body}");

        runtime.shutdown();
        ws_task.abort();
    }

    #[tokio::test]
    async fn readiness_rejects_a_fresh_signed_out_cloud_selection() {
        let app = crate::test_support::MockApp::new();
        app.configure(crate::service::Mode::Cloud, None);
        let runtime = crate::test_support::start_runtime(&app).await;
        let address = runtime
            .diagnostics_addr()
            .expect("the diagnostics listener starts");

        // A fresh Cloud install is signed out and has no composed relay. The
        // placeholder local authority must not be reported as a ready
        // Standalone service.
        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("\"status\":\"not_ready\""), "{body}");
        assert!(body.contains("\"cloud_ready\":false"), "{body}");
        assert!(body.contains("\"standalone_ready\":false"), "{body}");

        runtime.shutdown();
    }

    #[tokio::test]
    async fn readiness_rejects_a_failed_standalone_relay_composition() {
        let app = crate::test_support::MockApp::new();
        let mut profile = crate::test_support::standalone_profile("wss://relay.example.test/v1/ws");
        // A secure Standalone profile whose configured CA bundle is missing
        // cannot compose its relay router.
        profile.ca_pem_path = Some(app.state_dir().join("missing-standalone-ca.pem"));
        let hub = Hub::open(HubConfig::new(app.state_dir().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::standalone(&profile.authority_id).unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let runtime = Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            None,
            crate::test_support::INSTALLATION,
            Some(&profile),
            ServiceSelection::standalone(),
        )
        .await;
        assert!(
            runtime.router().is_err(),
            "the missing CA must prevent relay composition"
        );
        let address = runtime
            .diagnostics_addr()
            .expect("the diagnostics listener starts");

        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 503, "{body}");
        assert!(body.contains("\"status\":\"not_ready\""), "{body}");
        assert!(body.contains("\"cloud_ready\":false"), "{body}");
        assert!(body.contains("\"standalone_ready\":false"), "{body}");

        runtime.shutdown();
    }

    #[tokio::test]
    async fn readiness_accepts_a_healthy_enrolled_standalone_relay() {
        let (app, runtime) = crate::test_support::enrolled_standalone_app().await;
        assert!(
            runtime.router().is_ok(),
            "the enrolled Standalone profile composes a relay router"
        );
        let address = runtime
            .diagnostics_addr()
            .expect("the diagnostics listener starts");

        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200, "{body}");
        assert!(body.contains("\"status\":\"ready\""), "{body}");
        assert!(body.contains("\"cloud_ready\":false"), "{body}");
        assert!(body.contains("\"standalone_ready\":true"), "{body}");

        app.state().shutdown();
    }

    #[tokio::test]
    async fn cloud_transport_configuration_failure_is_not_reported_as_disabled() {
        let state = TempState::new();
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::cloud("ws", "local").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        // A Cloud credential that cannot be turned into a relay route: the URL
        // scheme is unsupported, so transport composition fails before a router
        // exists.
        let credential = RelayCredential {
            ws_url: "https://relay.invalid".to_string(),
            ..test_credential(SocketAddr::from(([127, 0, 0, 1], 1)))
        };

        let runtime = Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            Some(credential),
            "runtime-test",
            None,
            ServiceSelection::cloud(false),
        )
        .await;

        let snapshot = runtime.snapshot();
        assert_eq!(
            snapshot.cloud.state,
            CloudState::Stopped,
            "a Cloud-selected Hub with a transport configuration error is stopped, not disabled"
        );
        assert_ne!(snapshot.cloud.state, CloudState::Disabled);
        let error = snapshot
            .cloud
            .last_error
            .expect("the transport configuration failure reaches the Cloud status");
        assert_eq!(error.layer, ErrorLayer::Transport);
        assert_eq!(error.code, "transport_configuration_failed");
        assert!(
            !error.message.contains("relay.invalid"),
            "the diagnostic summary is redacted and display-safe"
        );
        runtime.shutdown();
    }

    #[tokio::test]
    async fn snapshot_is_canonical_and_carries_build_uptime_and_errors() {
        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        runtime.record_error(
            "store_write_failed",
            ErrorLayer::Store,
            "disk write failed password=hunter2",
        );

        let snapshot = runtime.snapshot();
        assert_eq!(
            snapshot.schema_version,
            whalerein_hub::runtime::SNAPSHOT_SCHEMA_VERSION
        );
        assert_eq!(snapshot.build.version, env!("CARGO_PKG_VERSION"));
        assert!(snapshot.started_at_unix_ms > 0);
        assert!(snapshot.uptime_seconds().is_some());
        assert_eq!(snapshot.cloud.state, CloudState::Disabled);
        assert_eq!(snapshot.recent_errors.len(), 1);
        assert_eq!(snapshot.recent_errors[0].code, "store_write_failed");
        assert!(!snapshot.recent_errors[0].message.contains("hunter2"));

        let json = serde_json::to_value(&snapshot).unwrap();
        assert_eq!(json["schema_version"], snapshot.schema_version);
        assert!(json["started_at_unix_ms"].as_i64().unwrap() > 0);
        assert!(json["build"]["version"].is_string());
        runtime.shutdown();
    }

    #[tokio::test]
    async fn runtime_startup_installs_one_redacted_log_writer() {
        let state = TempState::new();
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        install_logging(&hub);

        logging::info(
            LogFields::new("runtime", "startup_probe"),
            "startup failed password=hunter2",
        );

        let log_dir = state.path().join("host").join("logs");
        let deadline = Instant::now() + Duration::from_secs(2);
        let contents = loop {
            let mut collected = String::new();
            if let Ok(entries) = std::fs::read_dir(&log_dir) {
                for entry in entries.filter_map(Result::ok) {
                    let path = entry.path();
                    if path
                        .file_name()
                        .and_then(|name| name.to_str())
                        .is_some_and(|name| name.starts_with("hub.jsonl"))
                    {
                        collected.push_str(&std::fs::read_to_string(&path).unwrap_or_default());
                    }
                }
            }
            if collected.contains("startup_probe") || Instant::now() >= deadline {
                break collected;
            }
            tokio::time::sleep(Duration::from_millis(20)).await;
        };

        let matching = contents
            .lines()
            .filter(|line| line.contains("\"event\":\"startup_probe\""))
            .collect::<Vec<_>>();
        assert_eq!(matching.len(), 1, "one event is one record: {contents}");
        assert!(matching[0].contains("\"component\":\"runtime\""));
        assert!(matching[0].contains("[REDACTED]"));
        assert!(!matching[0].contains("hunter2"));
    }

    #[tokio::test]
    async fn snapshot_command_returns_canonical_runtime_snapshot() {
        let state = TempState::new();
        let app = crate::state::AppState::new();
        app.set_runtime(test_runtime(&state).await);

        let snapshot = app.runtime_snapshot().expect("snapshot command succeeds");
        assert_eq!(
            snapshot.schema_version,
            whalerein_hub::runtime::SNAPSHOT_SCHEMA_VERSION
        );
        assert_eq!(snapshot.build.name, "whalerein-hub");
        assert!(snapshot.started_at_unix_ms > 0);
        assert!(app
            .diagnostics_endpoint()
            .unwrap()
            .is_some_and(|endpoint| endpoint.starts_with("127.0.0.1:")));

        app.shutdown();
    }

    #[test]
    fn app_no_longer_owns_a_supervisor_module() {
        let legacy = Path::new(env!("CARGO_MANIFEST_DIR")).join("src/supervisor.rs");
        assert!(
            !legacy.exists(),
            "source reconciliation lives in runtime::supervisor"
        );
    }

    #[tokio::test]
    async fn diagnostics_endpoint_is_loopback_and_serves_the_snapshot() {
        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        let address = runtime
            .diagnostics_addr()
            .expect("diagnostics listener started");
        assert!(address.ip().is_loopback());
        assert_ne!(address.port(), 0);
        assert_eq!(
            runtime.diagnostics_endpoint().as_deref(),
            Some(address.to_string().as_str())
        );

        let (status, body) = fetch(
            address,
            "GET /debug/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("\"schema_version\""));
        assert!(body.contains("\"started_at_unix_ms\""));
        runtime.shutdown();
    }

    async fn fetch(address: SocketAddr, request: &str) -> (u16, String) {
        tokio::time::timeout(Duration::from_secs(5), async {
            let mut stream = TcpStream::connect(address).await.expect("connect");
            stream
                .write_all(request.as_bytes())
                .await
                .expect("request writes");
            let mut response = String::new();
            stream
                .read_to_string(&mut response)
                .await
                .expect("response reads");
            let status = response
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .and_then(|value| value.parse().ok())
                .expect("status code");
            let body = response
                .split_once("\r\n\r\n")
                .map(|(_, body)| body.to_string())
                .unwrap_or_default();
            (status, body)
        })
        .await
        .expect("request completes")
    }

    #[tokio::test]
    async fn a_failed_diagnostics_listener_is_reported_without_stopping_the_runtime() {
        let _metrics_guard = METRICS_ENV_LOCK.lock().await;
        std::env::set_var("WHALEREIN_HUB_METRICS_ADDR", "0.0.0.0:0");
        let state = TempState::new();
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::standalone("runtime-test").unwrap(),
            ServiceMode::Standalone,
        )
        .unwrap();
        let runtime = Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            None,
            "runtime-test",
            None,
            ServiceSelection::standalone(),
        )
        .await;
        std::env::remove_var("WHALEREIN_HUB_METRICS_ADDR");
        drop(_metrics_guard);
        assert!(runtime.diagnostics_endpoint().is_none());
        let snapshot = runtime.snapshot();
        assert!(snapshot
            .recent_errors
            .iter()
            .any(|recent| recent.code == "diagnostics_server_failed"));
        // The rest of the runtime still works.
        assert!(runtime.hub().service_status().mode.is_some());
        runtime.shutdown();
    }

    #[tokio::test]
    async fn snapshot_projects_registered_sources() {
        use whalerein_hub::synthetic::{SyntheticAdapter, SyntheticInstanceSpec};
        use whalerein_hub::StoreKind;

        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        let hub = runtime.hub();
        hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
            SyntheticInstanceSpec::new(
                "synthetic-registration",
                "Synthetic · web",
                "synthetic-fingerprint",
                StoreKind::Isolated,
            ),
        ])))
        .unwrap();
        let source = hub.discover().await.unwrap().remove(0);
        let registered = hub.attach(&source).await.unwrap();
        hub.set_checked(&registered.public_id, true).unwrap();
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.sources.len(), 1);
        assert_eq!(snapshot.sources[0].label, "synthetic · Synthetic · web");
        runtime.shutdown();
    }

    #[tokio::test]
    async fn reconfigure_rejects_an_invalid_cloud_authority() {
        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        let mut credential = test_credential(SocketAddr::from(([127, 0, 0, 1], 1)));
        credential.workspace_id = "bad authority".to_string();
        let error = runtime
            .reconfigure("runtime-test", Some(&credential), None)
            .await
            .unwrap_err();
        assert!(error.contains("authority id"), "{error}");
        runtime.shutdown();
    }

    #[tokio::test]
    async fn reconfigure_after_shutdown_is_refused() {
        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        runtime.shutdown();
        let error = runtime
            .reconfigure(
                "runtime-test",
                None,
                Some(&crate::test_support::standalone_profile(
                    "wss://relay.example.test/v1/ws",
                )),
            )
            .await
            .unwrap_err();
        assert_eq!(error, "The Hub is shutting down.");
        // Both shutdown paths are idempotent once the runtime is stopped.
        runtime.shutdown();
        runtime.shutdown_gracefully().await;
        assert!(runtime.hub().is_closed());
    }

    #[tokio::test]
    async fn transport_configuration_failure_is_reported_in_the_cloud_status() {
        let state = TempState::new();
        let (relay, server) = stalled_ws().await;
        let runtime = test_cloud_runtime(&state, relay).await;
        let mut credential = test_credential(relay);
        credential.ws_url = "http://not-ws".to_string();
        let error = runtime
            .reconfigure("runtime-test", Some(&credential), None)
            .await
            .unwrap_err();
        assert!(error.contains("Cloud WebSocket URL"), "{error}");
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Stopped);
        assert!(snapshot
            .recent_errors
            .iter()
            .any(|recent| recent.code == "transport_configuration_failed"));
        let cloud_error = snapshot.cloud.last_error.expect("cloud error");
        assert!(cloud_error.message.contains("Cloud WebSocket URL"));
        server.abort();
        runtime.shutdown_gracefully().await;
    }

    #[tokio::test]
    async fn a_cloud_hub_without_a_router_reports_stopped_and_the_last_error() {
        let state = TempState::new();
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::cloud("ws", "local").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let runtime = Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            None,
            "runtime-test",
            None,
            ServiceSelection::cloud(false),
        )
        .await;
        runtime.record_error(
            "transport_stopped",
            ErrorLayer::Transport,
            "the relay transport stopped",
        );
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Stopped);
        let error = snapshot.cloud.last_error.expect("recorded error");
        assert_eq!(error.code, "transport_stopped");
        assert_eq!(error.layer, ErrorLayer::Transport);
        runtime.shutdown();
    }

    #[tokio::test]
    async fn a_standalone_hub_does_not_report_a_cloud_error() {
        let state = TempState::new();
        let runtime = test_runtime(&state).await;
        runtime.record_error(
            "transport_stopped",
            ErrorLayer::Transport,
            "the relay transport stopped",
        );
        let snapshot = runtime.snapshot();
        assert_eq!(snapshot.cloud.state, CloudState::Disabled);
        assert!(snapshot.cloud.last_error.is_none());
        assert!(snapshot
            .recent_errors
            .iter()
            .any(|recent| recent.code == "transport_stopped"));
        runtime.shutdown();
    }

    /// A loopback Cloud/​Access HTTP fixture. `reply` receives the request
    /// ordinal, the exact path, and the body, and returns status plus JSON.
    async fn serve_cloud_http<F>(
        listener: tokio::net::TcpListener,
        seen: SeenCloudRequests,
        reply: F,
    ) where
        F: Fn(usize, &str, &[u8]) -> (u16, String) + Send + Sync + 'static,
    {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some((path, body)) = read_test_http_request(&mut stream).await else {
                continue;
            };
            let index = {
                let mut seen = seen.lock().unwrap();
                let index = seen.len();
                seen.push((path.clone(), body.clone()));
                index
            };
            let (status, body) = reply(index, &path, &body);
            let reason = match status {
                200 => "OK",
                404 => "Not Found",
                _ => "Internal Server Error",
            };
            let response = format!(
                "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.flush().await;
        }
    }

    async fn read_test_http_request(stream: &mut TcpStream) -> Option<(String, Vec<u8>)> {
        let mut buffer = Vec::new();
        let mut chunk = [0u8; 4096];
        loop {
            let read = stream.read(&mut chunk).await.ok()?;
            if read == 0 {
                return None;
            }
            buffer.extend_from_slice(&chunk[..read]);
            let Some(end) = buffer.windows(4).position(|window| window == b"\r\n\r\n") else {
                continue;
            };
            let head = String::from_utf8_lossy(&buffer[..end]).to_string();
            let path = head.lines().next()?.split_whitespace().nth(1)?.to_string();
            let content_length = head
                .lines()
                .find_map(|line| {
                    line.to_ascii_lowercase()
                        .strip_prefix("content-length:")
                        .and_then(|value| value.trim().parse::<usize>().ok())
                })
                .unwrap_or(0);
            while buffer.len() < end + 4 + content_length {
                let read = stream.read(&mut chunk).await.ok()?;
                if read == 0 {
                    return None;
                }
                buffer.extend_from_slice(&chunk[..read]);
            }
            let body = buffer[end + 4..end + 4 + content_length].to_vec();
            return Some((path, body));
        }
    }

    fn cloud_candidates(origin: &str) -> String {
        serde_json::json!({
            "candidates": [{
                "nodeId": "node-2",
                "regionId": "local",
                "httpsUrl": origin,
            }]
        })
        .to_string()
    }

    fn enrollment_authorization_for_region(
        origin: &str,
        host_id: &str,
        identity: &HostIdentity,
        region: &str,
    ) -> serde_json::Value {
        use base64::engine::general_purpose::STANDARD;
        use base64::Engine as _;
        serde_json::json!({
            "authorization": {
                "authVersion": "whalerein/v1/ext-auth-v1",
                "purpose": "host_enrollment",
                "hostId": host_id,
                "issuer": origin,
                "audience": origin,
                "regionId": region,
                "expiresAtUnixMs": whalerein_hub::util::now_unix_ms() + 60_000,
                "hostPublicKeys": [
                    STANDARD.encode(identity.authorization_public_key()),
                    STANDARD.encode(identity.pq_public_key()),
                ],
                "authorizationId": "authorization-1",
                "operationId": "op-1",
                "workspaceId": "ws",
                "enrollmentRevision": "1",
                "nonce": STANDARD.encode([7u8; 16]),
            }
        })
    }

    fn credential_recovery_authorization(
        origin: &str,
        host_id: &str,
        identity: &HostIdentity,
    ) -> serde_json::Value {
        credential_recovery_authorization_for_region(origin, host_id, identity, "local")
    }

    fn credential_recovery_authorization_for_region(
        origin: &str,
        host_id: &str,
        identity: &HostIdentity,
        region: &str,
    ) -> serde_json::Value {
        // An idle Host already has an enrollment; Central migrates it with a
        // credential-recovery authorization that the target Access node
        // replaces through /v1/enrollments/hosts/{host}/credential.
        let mut authorization =
            enrollment_authorization_for_region(origin, host_id, identity, region);
        authorization["authorization"]["purpose"] = serde_json::json!("host_credential_recovery");
        authorization
    }

    fn credential_replacement_response(host_id: &str, ws_url: &str) -> String {
        serde_json::json!({
            "credential": {
                "password": "secret",
                "hostId": host_id,
                "wsUrl": ws_url,
                "username": "host",
                "nodeId": "node-2",
                "incarnation": "2",
                "authorityPublicKey": "A".repeat(43),
            },
            "state": "enrollment_ready",
            "revision": "1",
        })
        .to_string()
    }

    /// A replay of an already-committed recovery operation carries the revision
    /// but no second credential. Hub must reject it and keep retrying instead
    /// of applying an empty credential or treating the replay as success.
    fn credential_free_replay_response() -> String {
        serde_json::json!({
            "credential": {
                "password": "",
                "hostId": "",
                "wsUrl": "",
                "username": "",
                "nodeId": "",
                "incarnation": "",
                "authorityPublicKey": "",
            },
            "state": "enrollment_pending",
            "revision": "1",
        })
        .to_string()
    }

    fn idle_route_credential(issuer: &str, ws_url: String) -> RelayCredential {
        RelayCredential {
            ws_url,
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node-1".to_string(),
            incarnation: "1".to_string(),
            authority_public_key: "A".repeat(43),
            access_origin: "https://access.example".to_string(),
            issuer: issuer.to_string(),
            workspace_id: "ws".to_string(),
            region: "local".to_string(),
            service: "service".to_string(),
            environment: "local".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        }
    }

    async fn cloud_runtime_with_identity(
        state: &TempState,
        identity: Arc<HostIdentity>,
        credential: RelayCredential,
    ) -> Arc<Runtime> {
        let _metrics_guard = METRICS_ENV_LOCK.lock().await;
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::cloud("ws", "local").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        Runtime::start_async(
            hub,
            identity,
            Some(credential),
            "runtime-test",
            None,
            ServiceSelection::cloud(false),
        )
        .await
    }

    #[tokio::test]
    async fn idle_route_monitor_switches_and_persists_the_migrated_credential() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let (target_relay, target_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let authorization = credential_recovery_authorization(&origin, "runtime-test", &identity);
        let target_ws = format!("ws://{target_relay}");
        let enrolled = credential_replacement_response("runtime-test", &target_ws);
        let candidates = cloud_candidates(&origin);
        let target_origin = origin.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn(serve_cloud_http(
            listener,
            Arc::clone(&seen),
            move |index, path, _body| match (index, path) {
                (0, "/api/v1/hub/candidates") => (200, candidates.clone()),
                (1 | 2, "/healthz") => (200, "{\"status\":\"ok\"}".to_string()),
                (3, "/api/v1/hub/route-check") => (
                    200,
                    serde_json::json!({
                        "action": "switch",
                        "reason": "better_node",
                        "authorization": authorization["authorization"],
                        "target": {
                            "accessOrigin": target_origin.clone(),
                            "region": "local",
                        },
                        "candidates": [],
                    })
                    .to_string(),
                ),
                (4, "/v1/enrollments/hosts/runtime-test/credential") => (200, enrolled.clone()),
                _ => (404, "{}".to_string()),
            },
        ));

        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            router,
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(5),
            },
            || true,
        ));
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .expect("the idle monitor must finish after a switch")
            .expect("monitor task");

        let saved_path = state.path().join("relay-credential-local.json");
        let saved: RelayCredential = serde_json::from_slice(
            &std::fs::read(&saved_path).expect("the migrated credential must be persisted"),
        )
        .expect("persisted credential");
        assert_eq!(saved.node_id, "node-2");
        assert_eq!(saved.ws_url, target_ws);
        assert_eq!(saved.access_origin, origin);

        let seen = seen.lock().unwrap();
        assert_eq!(
            seen.iter()
                .filter(|(path, _)| path == "/api/v1/hub/candidates")
                .count(),
            1
        );
        assert!(seen
            .iter()
            .any(|(path, _)| path == "/api/v1/hub/route-check"));
        assert!(seen
            .iter()
            .any(|(path, _)| path == "/v1/enrollments/hosts/runtime-test/credential"));
        assert!(
            seen.iter().all(|(path, _)| path != "/v1/enrollments/hosts"),
            "an idle migration replaces the credential, never fresh-enrolls"
        );
        let (_, credential_body) = seen
            .iter()
            .find(|(path, _)| path == "/v1/enrollments/hosts/runtime-test/credential")
            .expect("credential replacement request");
        let credential_body: serde_json::Value =
            serde_json::from_slice(credential_body).expect("replacement body");
        assert_eq!(
            credential_body["authorization"]["purpose"], "host_credential_recovery",
            "the target node must receive the recovery authorization"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_retries_a_credential_free_replay_until_fresh_recovery() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let (target_relay, target_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let authorization = credential_recovery_authorization(&origin, "runtime-test", &identity);
        let mut fresh = credential_recovery_authorization(&origin, "runtime-test", &identity);
        fresh["authorization"]["authorizationId"] = serde_json::json!("authorization-2");
        fresh["authorization"]["operationId"] = serde_json::json!("op-2");
        let target_ws = format!("ws://{target_relay}");
        let enrolled = credential_replacement_response("runtime-test", &target_ws);
        let replay = credential_free_replay_response();
        let candidates = cloud_candidates(&origin);
        let target_origin = origin.clone();
        let (first_replay, first_replay_rx) = tokio::sync::oneshot::channel();
        let proceed = Arc::new(tokio::sync::Notify::new());
        let proceed_server = Arc::clone(&proceed);
        let counts = Arc::new(Mutex::new([0usize; 2]));
        let counts_server = Arc::clone(&counts);
        let server = tokio::spawn(async move {
            let mut first_replay = Some(first_replay);
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let Some((path, _body)) = read_test_http_request(&mut stream).await else {
                    continue;
                };
                let (status, body) = match path.as_str() {
                    "/api/v1/hub/candidates" => (200, candidates.clone()),
                    "/healthz" => (200, "{\"status\":\"ok\"}".to_string()),
                    "/api/v1/hub/route-check" => {
                        let number = {
                            let mut counts = counts_server.lock().unwrap();
                            counts[0] += 1;
                            counts[0]
                        };
                        let authorization = if number == 1 {
                            &authorization
                        } else {
                            // A retry after the lost response needs a fresh
                            // recovery authorization, which the test fixture
                            // gates so the old route can be observed first.
                            proceed_server.notified().await;
                            &fresh
                        };
                        (
                            200,
                            serde_json::json!({
                                "action": "switch",
                                "reason": "better_node",
                                "authorization": authorization["authorization"],
                                "target": {
                                    "accessOrigin": target_origin.clone(),
                                    "region": "local",
                                },
                                "candidates": [],
                            })
                            .to_string(),
                        )
                    }
                    "/v1/enrollments/hosts/runtime-test/credential" => {
                        let number = {
                            let mut counts = counts_server.lock().unwrap();
                            counts[1] += 1;
                            counts[1]
                        };
                        if number == 1 {
                            if let Some(sender) = first_replay.take() {
                                let _ = sender.send(());
                            }
                            (200, replay.clone())
                        } else {
                            (200, enrolled.clone())
                        }
                    }
                    _ => (404, "{}".to_string()),
                };
                let reason = match status {
                    200 => "OK",
                    404 => "Not Found",
                    _ => "Internal Server Error",
                };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });

        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            Arc::clone(&router),
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(5),
            },
            || true,
        ));

        tokio::time::timeout(Duration::from_secs(10), first_replay_rx)
            .await
            .expect("the target credential attempt must be observed")
            .expect("the fixture must signal the replay");
        // A credential-free replay is not a successful migration: the old
        // route keeps serving and no unusable credential is persisted.
        assert!(
            runtime
                .router()
                .is_ok_and(|live| Arc::ptr_eq(&live, &router)),
            "a credential-free replay must not replace the live route"
        );
        assert!(
            !state.path().join("relay-credential-local.json").exists(),
            "a credential-free replay must not be persisted"
        );

        proceed.notify_one();
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .expect("the monitor completes after fresh recovery succeeds")
            .expect("monitor task");
        let saved_path = state.path().join("relay-credential-local.json");
        let saved: RelayCredential = serde_json::from_slice(
            &std::fs::read(&saved_path).expect("the fresh recovery credential must be persisted"),
        )
        .expect("persisted credential");
        assert_eq!(saved.node_id, "node-2");
        assert_eq!(saved.ws_url, target_ws);
        assert_eq!(
            *counts.lock().unwrap(),
            [2, 2],
            "one replay and one fresh recovery attempt must be observed"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_does_not_apply_a_stale_migration_after_a_service_switch() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let (target_relay, target_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let authorization = credential_recovery_authorization(&origin, "runtime-test", &identity);
        let target_ws = format!("ws://{target_relay}");
        let enrolled = credential_replacement_response("runtime-test", &target_ws);
        let candidates = cloud_candidates(&origin);
        let target_origin = origin.clone();
        let (route_check_seen, route_check_wait) = tokio::sync::oneshot::channel();
        let release_route_check = Arc::new(tokio::sync::Notify::new());
        let release_server = Arc::clone(&release_route_check);
        // Keep Central's switch decision pending until the owner's transition
        // commits, modelling a monitor that is in flight when the selection
        // changes. The fixture is async so it never blocks a runtime worker.
        let server = tokio::spawn(async move {
            let mut route_check_seen = Some(route_check_seen);
            loop {
                let Ok((mut stream, _)) = listener.accept().await else {
                    return;
                };
                let Some((path, _body)) = read_test_http_request(&mut stream).await else {
                    continue;
                };
                let (status, body) = match path.as_str() {
                    "/api/v1/hub/candidates" => (200, candidates.clone()),
                    "/healthz" => (200, "{\"status\":\"ok\"}".to_string()),
                    "/api/v1/hub/route-check" => {
                        if let Some(seen) = route_check_seen.take() {
                            let _ = seen.send(());
                        }
                        release_server.notified().await;
                        (
                            200,
                            serde_json::json!({
                                "action": "switch",
                                "reason": "better_node",
                                "authorization": authorization["authorization"],
                                "target": {
                                    "accessOrigin": target_origin.clone(),
                                    "region": "local",
                                },
                                "candidates": [],
                            })
                            .to_string(),
                        )
                    }
                    "/v1/enrollments/hosts/runtime-test/credential" => (200, enrolled.clone()),
                    _ => (404, "{}".to_string()),
                };
                let reason = if status == 200 { "OK" } else { "Not Found" };
                let response = format!(
                    "HTTP/1.1 {status} {reason}\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                let _ = stream.write_all(response.as_bytes()).await;
                let _ = stream.flush().await;
            }
        });

        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            router,
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(5),
            },
            || true,
        ));

        tokio::time::timeout(Duration::from_secs(10), route_check_wait)
            .await
            .expect("the monitor must consult Central while idle")
            .expect("route-check signal");

        // The owner leaves Cloud while the migration is in flight. The runtime
        // replaces the relay and binds the Standalone authority.
        runtime
            .reconfigure("runtime-test", None, None)
            .await
            .expect("Standalone selection");
        assert_eq!(
            runtime.hub().service_status().mode,
            Some(ServiceMode::Standalone)
        );

        release_route_check.notify_one();
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .expect("the stale migration must stop the monitor")
            .expect("monitor task");

        assert_eq!(
            runtime.hub().service_status().mode,
            Some(ServiceMode::Standalone),
            "a stale route migration must not write Cloud authority"
        );
        assert!(
            runtime.router().is_err(),
            "a stale route migration must not restart a Cloud relay"
        );
        assert!(
            !state.path().join("relay-credential-local.json").exists(),
            "a stale route migration must not persist its credential"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_rechecks_idle_after_the_route_decision() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let authorization = credential_recovery_authorization(&origin, "runtime-test", &identity);
        let enrolled = credential_replacement_response("runtime-test", "ws://127.0.0.1:1");
        let candidates = cloud_candidates(&origin);
        let target_origin = origin.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn(serve_cloud_http(
            listener,
            Arc::clone(&seen),
            move |index, path, _body| match (index, path) {
                (0, "/api/v1/hub/candidates") => (200, candidates.clone()),
                (1 | 2, "/healthz") => (200, "{\"status\":\"ok\"}".to_string()),
                (3, "/api/v1/hub/route-check") => (
                    200,
                    serde_json::json!({
                        "action": "switch",
                        "reason": "better_node",
                        "authorization": authorization["authorization"],
                        "target": {
                            "accessOrigin": target_origin.clone(),
                            "region": "local",
                        },
                        "candidates": [],
                    })
                    .to_string(),
                ),
                (4, "/v1/enrollments/hosts/runtime-test/credential") => (200, enrolled.clone()),
                _ => (500, "{}".to_string()),
            },
        ));

        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let idle_calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let idle_for_monitor = Arc::clone(&idle_calls);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            router,
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(5),
            },
            move || idle_for_monitor.fetch_add(1, Ordering::SeqCst) < 2,
        ));

        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let decided = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .any(|(path, _)| path == "/api/v1/hub/route-check");
                if decided {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the monitor must consult Central while idle");
        tokio::time::timeout(Duration::from_secs(10), async {
            while idle_calls.load(Ordering::SeqCst) < 3 {
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("the switch decision must be re-checked against the idle predicate");
        assert!(
            !state.path().join("relay-credential-local.json").exists(),
            "a client that connected before the switch must keep the current route"
        );
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), monitor)
            .await
            .expect("the monitor must stop on shutdown")
            .expect("monitor task");
        assert!(idle_calls.load(Ordering::SeqCst) >= 3);

        runtime.shutdown();
        server.abort();
        relay_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_keeps_the_live_route_and_retries_a_transient_compose_failure() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let (target_relay, target_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());

        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let authorization = credential_recovery_authorization_for_region(
            &origin,
            "runtime-test",
            &identity,
            "other",
        );
        let target_ws = format!("ws://{target_relay}");
        let enrolled = credential_replacement_response("runtime-test", &target_ws);
        let candidates = cloud_candidates(&origin);
        let target_origin = origin.clone();
        let seen = Arc::new(Mutex::new(Vec::new()));
        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let old_router = runtime.router().expect("old cloud router");
        let old_authority = runtime.hub().authority().expect("old authority");
        // Block the next route-generation write so the migrated credential
        // cannot compose, even though Central accepted it.
        let route_generation = state.path().join("host").join("cloud-route-generation");
        std::fs::remove_file(&route_generation).expect("initial route generation");
        std::fs::create_dir(&route_generation).unwrap();
        let route_checks = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let route_checks_reply = Arc::clone(&route_checks);
        let retry_observed = Arc::new(Mutex::new(None));
        let retry_observed_reply = Arc::clone(&retry_observed);
        let runtime_for_server = Arc::clone(&runtime);
        let old_router_for_server = Arc::clone(&old_router);
        let old_authority_for_server = old_authority.clone();
        let state_for_server = state.path().to_path_buf();
        let counter_for_server = route_generation.clone();
        let server = tokio::spawn(serve_cloud_http(
            listener,
            Arc::clone(&seen),
            move |_index, path, _body| match path {
                "/api/v1/hub/candidates" => (200, candidates.clone()),
                "/healthz" => (200, "{\"status\":\"ok\"}".to_string()),
                "/api/v1/hub/route-check" => {
                    let attempt =
                        route_checks_reply.fetch_add(1, std::sync::atomic::Ordering::SeqCst) + 1;
                    if attempt == 2 {
                        // The first switch failed to compose; unblock the retry
                        // after proving the failed attempt left the live route,
                        // authority and persisted credentials untouched.
                        let _ = std::fs::remove_dir(&counter_for_server);
                        let live_is_old = runtime_for_server
                            .router()
                            .ok()
                            .is_some_and(|live| Arc::ptr_eq(&live, &old_router_for_server));
                        let authority_is_old = runtime_for_server.hub().authority().as_ref()
                            == Some(&old_authority_for_server);
                        let credential_saved = state_for_server
                            .join("relay-credential-local.json")
                            .exists();
                        *retry_observed_reply.lock().unwrap() =
                            Some((live_is_old, authority_is_old, credential_saved));
                    }
                    (
                        200,
                        serde_json::json!({
                            "action": "switch",
                            "reason": "better_node",
                            "authorization": authorization["authorization"],
                            "target": {
                                "accessOrigin": target_origin.clone(),
                                "region": "other",
                            },
                            "candidates": [],
                        })
                        .to_string(),
                    )
                }
                "/v1/enrollments/hosts/runtime-test/credential" => (200, enrolled.clone()),
                _ => (404, "{}".to_string()),
            },
        ));

        let (_shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            Arc::clone(&old_router),
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(5),
            },
            || true,
        ));
        tokio::time::timeout(Duration::from_secs(10), monitor)
            .await
            .expect("the idle monitor must finish after the migrated switch")
            .expect("monitor task");

        let (live_is_old, authority_is_old, credential_saved) = retry_observed
            .lock()
            .unwrap()
            .expect("the monitor must retry after a transient compose failure");
        assert!(
            live_is_old,
            "the live route must survive a failed compose until the retry"
        );
        assert!(
            authority_is_old,
            "a failed switch must not change the active authority"
        );
        assert!(
            !credential_saved,
            "a credential that cannot compose must not be persisted on the failed attempt"
        );
        let saved_path = state.path().join("relay-credential-local.json");
        let saved: RelayCredential = serde_json::from_slice(
            &std::fs::read(&saved_path).expect("the retried credential must be persisted"),
        )
        .expect("persisted credential");
        assert_eq!(saved.node_id, "node-2");
        assert_eq!(saved.ws_url, target_ws);
        let migrated = runtime
            .router()
            .expect("the migrated router must be installed");
        assert!(
            !Arc::ptr_eq(&migrated, &old_router),
            "the successful retry must install the migrated route"
        );
        let seen = seen.lock().unwrap();
        assert_eq!(
            route_checks.load(std::sync::atomic::Ordering::SeqCst),
            2,
            "the monitor must retry the route decision once"
        );
        assert!(
            seen.iter()
                .filter(|(path, _)| path == "/v1/enrollments/hosts/runtime-test/credential")
                .count()
                >= 2
        );
        assert!(
            seen.iter().all(|(path, _)| path != "/v1/enrollments/hosts"),
            "a migrated Host must not take the fresh-enrollment route"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
        target_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_exits_immediately_on_shutdown() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn(serve_cloud_http(
            listener,
            Arc::clone(&seen),
            |_index, _path, _body| (500, "{}".to_string()),
        ));
        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            router,
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_secs(30),
                check_interval: Duration::from_secs(600),
            },
            || true,
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(2), monitor)
            .await
            .expect("shutdown must interrupt the initial delay")
            .expect("monitor task");
        assert!(
            seen.lock().unwrap().is_empty(),
            "shutdown during the initial delay must not consult Central"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
    }

    #[tokio::test]
    async fn idle_route_monitor_refetches_candidates_after_an_empty_probe_set() {
        let state = TempState::new();
        let (relay, relay_task) = stalled_ws().await;
        let identity = Arc::new(HostIdentity::generate());
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("Cloud fixture listener");
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let candidates = cloud_candidates(&origin);
        let seen = Arc::new(Mutex::new(Vec::new()));
        let server = tokio::spawn(serve_cloud_http(
            listener,
            Arc::clone(&seen),
            move |_index, path, _body| match path {
                "/api/v1/hub/candidates" => (200, candidates.clone()),
                "/healthz" => (500, "{}".to_string()),
                _ => (500, "{}".to_string()),
            },
        ));
        let credential = idle_route_credential(&origin, format!("ws://{relay}"));
        let runtime = cloud_runtime_with_identity(&state, identity, credential.clone()).await;
        let router = runtime.router().expect("cloud router");
        let (shutdown_tx, shutdown_rx) = watch::channel(false);
        let monitor = tokio::spawn(run_idle_route_monitor_with(
            Arc::downgrade(&runtime),
            router,
            credential,
            "runtime-test".to_string(),
            shutdown_rx,
            IdleRouteTiming {
                initial_delay: Duration::from_millis(5),
                check_interval: Duration::from_millis(10),
            },
            || true,
        ));
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                let fetches = seen
                    .lock()
                    .unwrap()
                    .iter()
                    .filter(|(path, _)| path == "/api/v1/hub/candidates")
                    .count();
                if fetches >= 2 {
                    break;
                }
                tokio::time::sleep(Duration::from_millis(5)).await;
            }
        })
        .await
        .expect("stale candidates must be cleared before the next check");
        shutdown_tx.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(5), monitor)
            .await
            .expect("the monitor must stop on shutdown")
            .expect("monitor task");
        let seen = seen.lock().unwrap();
        assert!(
            !seen
                .iter()
                .any(|(path, _)| path == "/api/v1/hub/route-check"),
            "an empty probe set must not produce a route decision"
        );

        runtime.shutdown();
        server.abort();
        relay_task.abort();
    }
}
