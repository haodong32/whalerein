//! App-owned Hub runtime composition.
//!
//! One [`Runtime`] owns every handle that outlives a single tray command: the
//! Hub, the relay router, the diagnostic ring, metrics, the loopback health
//! server and the source supervisor. Tauri commands only read projections of
//! this runtime; they never parse broker details or reconcile sources
//! themselves.
//!
//! [`RuntimeSnapshot`] is the single status surface. A command may project it
//! for an existing window, but no command assembles cloud, source, channel,
//! watch or build status from independent fields.

mod supervisor;
mod transport;

use std::collections::HashMap;
use std::net::SocketAddr;
use std::sync::{Arc, Mutex, Weak};

use tokio::sync::watch;
use whalerein_hub::cloud::BrokerCredential;
use whalerein_hub::observe::health::{HealthProbe, HealthServer};
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::{Diagnostics, ErrorLayer};
use whalerein_hub::runtime::{
    channel_counts_by_source, process_started_at_unix_ms, source_state, watch_counts_by_source,
    BuildInfo, CloudState, CloudStatus, RuntimeSnapshot, SourceState, SourceStatus,
};
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::{CatalogInstance, Hub, ServiceMode};

use self::supervisor::SourceSupervisor;

/// Process-wide runtime. Construct it once during app setup.
pub(crate) struct Runtime {
    hub: Arc<Hub>,
    router: Option<Arc<HostRouter>>,
    identity: Arc<HostIdentity>,
    diagnostics: Arc<Diagnostics>,
    metrics: Arc<HubMetrics>,
    supervisor: SourceSupervisor,
    transport_shutdown: Option<watch::Sender<bool>>,
    started_at_unix_ms: i64,
    cloud_enabled: bool,
    startup_error: Mutex<Option<String>>,
    health: Mutex<Option<HealthServer>>,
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
        cloud: Option<BrokerCredential>,
        installation_id: &str,
    ) -> Arc<Self> {
        tauri::async_runtime::block_on(Self::start_async(hub, identity, cloud, installation_id))
    }

    /// Async constructor shared by startup and tests.
    pub(crate) async fn start_async(
        hub: Arc<Hub>,
        identity: Arc<HostIdentity>,
        cloud: Option<BrokerCredential>,
        installation_id: &str,
    ) -> Arc<Self> {
        let diagnostics = Arc::new(Diagnostics::new());
        let metrics = Arc::new(HubMetrics::new());
        let transport = transport::start(
            &hub,
            &identity,
            cloud.as_ref(),
            installation_id,
            &diagnostics,
            &metrics,
        );
        let cloud_enabled = cloud.is_some() && transport.error.is_none();
        if let Some(error) = &transport.error {
            diagnostics.record_error(
                "transport_configuration_failed",
                ErrorLayer::Transport,
                None::<String>,
                error.clone(),
            );
            metrics.record_error();
            metrics.set_recent_errors(diagnostics.len() as u64);
        }
        let supervisor = SourceSupervisor::start(Arc::clone(&hub));
        let runtime = Arc::new(Self {
            hub,
            router: transport.router,
            identity,
            diagnostics,
            metrics,
            supervisor,
            transport_shutdown: transport.shutdown,
            started_at_unix_ms: process_started_at_unix_ms(),
            cloud_enabled,
            startup_error: Mutex::new(transport.error),
            health: Mutex::new(None),
        });

        if let (Some(router), Some(receiver), Some(config)) =
            (runtime.router.clone(), transport.receiver, transport.config)
        {
            let weak = Arc::downgrade(&runtime);
            tokio::spawn(async move {
                if mqtt::run(router, config, receiver).await.is_err() {
                    if let Some(runtime) = weak.upgrade() {
                        // The transport error can name a broker endpoint, so
                        // only its stable code reaches the snapshot.
                        runtime.record_error(
                            "transport_stopped",
                            ErrorLayer::Transport,
                            "the relay transport stopped; check the broker settings and credentials",
                        );
                    }
                }
            });
        }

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

    pub(crate) fn hub(&self) -> Arc<Hub> {
        Arc::clone(&self.hub)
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
    pub(crate) fn snapshot(&self) -> RuntimeSnapshot {
        let service = self.hub.service_status();
        let cloud = match self.router.as_ref() {
            Some(router) => router.cloud_status(),
            None => CloudStatus {
                state: if self.cloud_enabled {
                    CloudState::Ready
                } else {
                    CloudState::Disabled
                },
                authority: service.authority.clone(),
                reconnects: 0,
                last_ready_unix_ms: None,
                last_error: None,
            },
        };
        let (channels, watches) = self
            .router
            .as_ref()
            .map(|router| router.channel_summaries())
            .unwrap_or_default();
        let channel_counts = channel_counts_by_source(&channels);
        let watch_counts = watch_counts_by_source(&watches);
        let sources: Vec<SourceStatus> = self
            .hub
            .owner_catalog()
            .map(|catalog| {
                catalog
                    .into_iter()
                    .map(|instance| source_status(instance, &channel_counts, &watch_counts))
                    .collect()
            })
            .unwrap_or_default();

        // Keep the metrics surface in step with the snapshot sample. Counters
        // owned by lower layers are not overwritten here.
        self.metrics.set_cloud_state(cloud.state);
        self.metrics.set_channels(channels.len() as u64);
        self.metrics.set_watches(watches.len() as u64);
        self.metrics
            .set_recent_errors(self.diagnostics.len() as u64);
        for state in [
            SourceState::Attached,
            SourceState::Connecting,
            SourceState::Offline,
            SourceState::Failed,
            SourceState::Stale,
        ] {
            self.metrics.set_source_count(
                state,
                sources
                    .iter()
                    .filter(|source| source.state == state)
                    .count() as u64,
            );
        }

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
        self.supervisor.stop();
        if let Some(sender) = &self.transport_shutdown {
            let _ = sender.send(true);
        }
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
        self.runtime
            .upgrade()
            .is_some_and(|runtime| !runtime.hub.is_closed())
    }

    fn cloud_ready(&self) -> bool {
        self.runtime
            .upgrade()
            .is_some_and(|runtime| runtime.cloud_enabled)
    }

    fn standalone_ready(&self) -> bool {
        self.runtime.upgrade().is_some_and(|runtime| {
            runtime.hub.service_status().mode == Some(ServiceMode::Standalone)
        })
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        self.runtime
            .upgrade()
            .map(|runtime| runtime.snapshot())
            .unwrap_or_default()
    }
}

#[cfg(test)]
mod tests {
    use std::path::{Path, PathBuf};

    use std::time::Duration;

    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpStream;
    use whalerein_hub::runtime::ErrorLayer;
    use whalerein_hub::{AuthorityId, HubConfig};

    use super::*;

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

    async fn test_runtime(state: &TempState) -> Arc<Runtime> {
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
        )
        .await
    }

    async fn test_cloud_runtime(state: &TempState, broker: SocketAddr) -> Arc<Runtime> {
        let hub = Hub::open(HubConfig::new(state.path().join("host"))).unwrap();
        hub.set_authority(
            AuthorityId::cloud("ws", "local").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        let credential = BrokerCredential {
            mqtt_url: format!("mqtt://{broker}"),
            username: "host".to_string(),
            password: "secret".to_string(),
            node_id: "node".to_string(),
            incarnation: "1".to_string(),
            // Thirty-two zero bytes in URL-safe base64.
            authority_public_key: "A".repeat(43),
            access_origin: "https://access.example".to_string(),
            workspace_id: "ws".to_string(),
            region: "local".to_string(),
            service: "service".to_string(),
            environment: "local".to_string(),
            enrollment_revision: "1".to_string(),
            operation_id: "op".to_string(),
        };
        Runtime::start_async(
            hub,
            Arc::new(HostIdentity::generate()),
            Some(credential),
            "runtime-test",
        )
        .await
    }

    /// A broker that accepts the TCP connection but never answers MQTT, so the
    /// transport stays in one connection attempt for the duration of a test.
    async fn stalled_broker() -> (SocketAddr, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
            .await
            .expect("a loopback broker listener");
        let address = listener.local_addr().unwrap();
        let task = tokio::spawn(async move {
            let mut held = Vec::new();
            while let Ok((stream, _)) = listener.accept().await {
                held.push(stream);
            }
        });
        (address, task)
    }

    #[tokio::test]
    async fn runtime_installs_observability_handles_into_the_router() {
        let state = TempState::new();
        let (broker, broker_task) = stalled_broker().await;
        let runtime = test_cloud_runtime(&state, broker).await;
        let router = runtime
            .router
            .as_ref()
            .expect("a Cloud runtime owns a relay router");

        // Route installation recorded readiness through the installed metrics.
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

        runtime.shutdown();
        broker_task.abort();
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
}
