//! Loopback-only health and debug HTTP server.
//!
//! The server binds an ephemeral loopback port by default. Setting
//! `WHALEREIN_HUB_METRICS_ADDR` pins that same listener to a fixed loopback
//! address (for example `127.0.0.1:9464`) so an external Prometheus can scrape
//! `/metrics`; non-loopback addresses are rejected. The listener exposes four
//! read-only GET routes. Readiness deliberately depends on the store and on
//! Cloud or Standalone service readiness, never on a source being attached.
//!
//! This is not a remote API: there is no configuration to bind a public
//! interface and no route that accepts request content.

use std::io;
use std::net::{Ipv4Addr, SocketAddr};
use std::sync::Arc;
use std::time::Duration;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::{TcpListener, TcpStream};
use tokio::sync::watch;
use tokio::task::{JoinHandle, JoinSet};

use crate::observe::metrics::HubMetrics;
use crate::runtime::RuntimeSnapshot;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const MAX_CONNECTIONS: usize = 16;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

/// Environment variable that pins the loopback health/metrics listener.
pub const METRICS_ADDR_ENV: &str = "WHALEREIN_HUB_METRICS_ADDR";

/// Resolve the configured listener address.
///
/// `None` keeps the ephemeral loopback port. A configured value must be a
/// numeric `host:port` whose IP is loopback; anything else is rejected so a
/// read-only diagnostics surface can never appear on another interface.
pub fn metrics_bind_addr(raw: Option<&str>) -> Result<Option<SocketAddr>, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(None);
    };
    let addr = raw.parse::<SocketAddr>().map_err(|_| {
        format!(
            "{METRICS_ADDR_ENV} must be a loopback host:port, for example 127.0.0.1:9464: {raw}"
        )
    })?;
    if !addr.ip().is_loopback() {
        return Err(format!(
            "{METRICS_ADDR_ENV} must bind a loopback address: {raw}"
        ));
    }
    Ok(Some(addr))
}

/// Whether the operator pinned a metrics listener.
///
/// An unset or blank value keeps the embedded Host from opening a listener it
/// was never asked to expose.
fn metrics_configured() -> bool {
    std::env::var(METRICS_ADDR_ENV)
        .ok()
        .is_some_and(|value| !value.trim().is_empty())
}

/// Facts the health server may inspect.
///
/// The trait intentionally has no source probe: an attached source is not a
/// readiness condition.
pub trait HealthProbe: Send + Sync {
    fn store_writable(&self) -> bool;
    fn cloud_ready(&self) -> bool;
    fn standalone_ready(&self) -> bool;
    fn snapshot(&self) -> RuntimeSnapshot;
}

/// Readiness = store writable AND (Cloud ready OR Standalone ready).
///
/// Sources are not consulted. A Hub with no source attached is still ready to
/// accept work.
pub fn is_ready(store_writable: bool, cloud_ready: bool, standalone_ready: bool) -> bool {
    store_writable && (cloud_ready || standalone_ready)
}

/// A running loopback health server.
pub struct HealthServer {
    addr: SocketAddr,
    shutdown: watch::Sender<bool>,
    task: JoinHandle<()>,
}

impl HealthServer {
    /// Bind the configured loopback address and serve until shutdown.
    ///
    /// Without `WHALEREIN_HUB_METRICS_ADDR` this keeps the historical
    /// ephemeral loopback port. The same listener serves `/metrics`,
    /// `/healthz`, `/readyz` and `/debug/state`, so pinning the address adds no
    /// second metrics surface.
    pub async fn start(probe: Arc<dyn HealthProbe>, metrics: Arc<HubMetrics>) -> io::Result<Self> {
        let configured = metrics_bind_addr(std::env::var(METRICS_ADDR_ENV).ok().as_deref())
            .map_err(|error| io::Error::new(io::ErrorKind::InvalidInput, error))?;
        let bind = configured.unwrap_or_else(|| SocketAddr::from((Ipv4Addr::LOCALHOST, 0)));
        Self::start_bound(bind, probe, metrics).await
    }

    /// Start only when `WHALEREIN_HUB_METRICS_ADDR` is set.
    ///
    /// An embedded relay must not open an undocumented ephemeral listener, so
    /// an unset or blank value returns `Ok(None)`. A set value keeps the same
    /// loopback-only validation and bind failure semantics as [`Self::start`].
    pub(crate) async fn start_if_configured(
        probe: Arc<dyn HealthProbe>,
        metrics: Arc<HubMetrics>,
    ) -> io::Result<Option<Self>> {
        if !metrics_configured() {
            return Ok(None);
        }
        Self::start(probe, metrics).await.map(Some)
    }

    async fn start_bound(
        bind: SocketAddr,
        probe: Arc<dyn HealthProbe>,
        metrics: Arc<HubMetrics>,
    ) -> io::Result<Self> {
        let listener = TcpListener::bind(bind).await?;
        let addr = listener.local_addr()?;
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "health server must bind a loopback address",
            ));
        }
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            let mut connections = JoinSet::new();
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    _ = connections.join_next(), if !connections.is_empty() => {}
                    accepted = listener.accept(), if connections.len() < MAX_CONNECTIONS => {
                        match accepted {
                            Ok((stream, _)) => {
                                connections.spawn(handle_connection(stream, probe.clone(), metrics.clone()));
                            }
                            Err(error) if error.kind() == io::ErrorKind::Interrupted => continue,
                            Err(_) => {
                                // A listener-level error is transient; keep the
                                // endpoint alive rather than dropping readiness.
                                tokio::time::sleep(Duration::from_millis(50)).await;
                            }
                        }
                    }
                }
            }
            connections.shutdown().await;
        });
        Ok(Self {
            addr,
            shutdown,
            task,
        })
    }

    /// The actual loopback address, including the ephemeral port.
    pub fn local_addr(&self) -> SocketAddr {
        self.addr
    }

    /// Stop accepting connections and wait for the accept loop to finish.
    pub async fn shutdown(mut self) {
        let _ = self.shutdown.send(true);
        let _ = (&mut self.task).await;
    }
}

impl Drop for HealthServer {
    fn drop(&mut self) {
        let _ = self.shutdown.send(true);
    }
}

async fn handle_connection(
    mut stream: TcpStream,
    probe: Arc<dyn HealthProbe>,
    metrics: Arc<HubMetrics>,
) {
    let response = match tokio::time::timeout(REQUEST_TIMEOUT, read_request(&mut stream)).await {
        Ok(Ok(Some((method, path)))) => route(&method, &path, probe.as_ref(), metrics.as_ref()),
        Ok(Ok(None)) => HttpResponse::bad_request(),
        Ok(Err(_)) | Err(_) => HttpResponse::bad_request(),
    };
    let _ = tokio::time::timeout(REQUEST_TIMEOUT, async {
        stream.write_all(&response.into_bytes()).await?;
        stream.shutdown().await
    })
    .await;
}

async fn read_request(stream: &mut TcpStream) -> io::Result<Option<(String, String)>> {
    let mut buffer = Vec::with_capacity(1024);
    let mut chunk = [0u8; 1024];
    loop {
        let read = stream.read(&mut chunk).await?;
        if read == 0 {
            return Ok(None);
        }
        buffer.extend_from_slice(&chunk[..read]);
        if buffer.len() > MAX_REQUEST_BYTES {
            return Ok(None);
        }
        if buffer.windows(4).any(|window| window == b"\r\n\r\n") {
            break;
        }
    }

    let text = String::from_utf8_lossy(&buffer);
    let line = text.lines().next().unwrap_or_default();
    let mut parts = line.split_whitespace();
    let Some(method) = parts.next() else {
        return Ok(None);
    };
    let Some(target) = parts.next() else {
        return Ok(None);
    };
    let Some(version) = parts.next() else {
        return Ok(None);
    };
    if !version.starts_with("HTTP/1.") {
        return Ok(None);
    }
    let path = target.split(['?', '#']).next().unwrap_or(target);
    Ok(Some((method.to_string(), path.to_string())))
}

fn route(method: &str, path: &str, probe: &dyn HealthProbe, metrics: &HubMetrics) -> HttpResponse {
    if method != "GET" {
        return HttpResponse::new(
            405,
            "application/json",
            r#"{"error":"method_not_allowed"}"#.to_string(),
        )
        .with_allow_get();
    }
    match path {
        "/healthz" => HttpResponse::new(200, "application/json", r#"{"status":"ok"}"#.to_string()),
        "/readyz" => {
            // Sample each probe exactly once. The status, checks and HTTP code
            // must all describe the same instant; a second probe pass could
            // report a contradicting body.
            let store_writable = probe.store_writable();
            let cloud_ready = probe.cloud_ready();
            let standalone_ready = probe.standalone_ready();
            let ready = is_ready(store_writable, cloud_ready, standalone_ready);
            let body = serde_json::json!({
                "status": if ready { "ready" } else { "not_ready" },
                "checks": {
                    "store_writable": store_writable,
                    "cloud_ready": cloud_ready,
                    "standalone_ready": standalone_ready,
                }
            })
            .to_string();
            HttpResponse::new(if ready { 200 } else { 503 }, "application/json", body)
        }
        "/metrics" => {
            // Observe and render under one lock so overlapping scrapes cannot
            // mix one snapshot's channels with another's watches.
            let body = metrics.scrape(&probe.snapshot());
            HttpResponse::new(200, "text/plain; version=0.0.4; charset=utf-8", body)
        }
        "/debug/state" => match probe.snapshot().diagnostics().to_json_pretty() {
            Ok(body) => HttpResponse::new(200, "application/json", body),
            Err(_) => HttpResponse::new(
                500,
                "application/json",
                r#"{"error":"snapshot_serialization_failed"}"#.to_string(),
            ),
        },
        _ => HttpResponse::new(
            404,
            "application/json",
            r#"{"error":"not_found"}"#.to_string(),
        ),
    }
}

struct HttpResponse {
    status: u16,
    content_type: &'static str,
    body: String,
    allow_get: bool,
}

impl HttpResponse {
    fn new(status: u16, content_type: &'static str, body: String) -> Self {
        Self {
            status,
            content_type,
            body,
            allow_get: false,
        }
    }

    fn bad_request() -> Self {
        Self::new(
            400,
            "application/json",
            r#"{"error":"bad_request"}"#.to_string(),
        )
    }

    fn with_allow_get(mut self) -> Self {
        self.allow_get = true;
        self
    }

    fn into_bytes(self) -> Vec<u8> {
        let allow = if self.allow_get { "Allow: GET\r\n" } else { "" };
        let response = format!(
            "HTTP/1.1 {} {}\r\nContent-Type: {}\r\nContent-Length: {}\r\nCache-Control: no-store\r\nConnection: close\r\n{}\r\n{}",
            self.status,
            reason(self.status),
            self.content_type,
            self.body.len(),
            allow,
            self.body
        );
        response.into_bytes()
    }
}

fn reason(status: u16) -> &'static str {
    match status {
        200 => "OK",
        400 => "Bad Request",
        404 => "Not Found",
        405 => "Method Not Allowed",
        500 => "Internal Server Error",
        503 => "Service Unavailable",
        _ => "Unknown",
    }
}

/// Test-only control of the process-wide bind variable.
///
/// The lock is shared by every unit test that starts a fixed listener so two
/// modules cannot observe each other's configured address.
#[cfg(test)]
pub(crate) mod test_support {
    use super::METRICS_ADDR_ENV;
    use std::ffi::OsString;

    pub(crate) static METRICS_ADDR_LOCK: tokio::sync::Mutex<()> = tokio::sync::Mutex::const_new(());

    /// Set or clear `WHALEREIN_HUB_METRICS_ADDR` and restore it on drop.
    pub(crate) struct MetricsAddrEnv {
        previous: Option<OsString>,
    }

    impl MetricsAddrEnv {
        pub(crate) fn set(value: Option<&str>) -> Self {
            let previous = std::env::var_os(METRICS_ADDR_ENV);
            match value {
                Some(value) => std::env::set_var(METRICS_ADDR_ENV, value),
                None => std::env::remove_var(METRICS_ADDR_ENV),
            }
            Self { previous }
        }
    }

    impl Drop for MetricsAddrEnv {
        fn drop(&mut self) {
            match self.previous.take() {
                Some(previous) => std::env::set_var(METRICS_ADDR_ENV, previous),
                None => std::env::remove_var(METRICS_ADDR_ENV),
            }
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::{MetricsAddrEnv, METRICS_ADDR_LOCK};
    use super::*;
    use crate::runtime::{
        ChannelState, ChannelSummary, CloudState, CloudStatus, RuntimeSnapshot, SourceState,
        SourceStatus, WatchState, WatchSummary,
    };
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct FakeProbe {
        store_writable: bool,
        cloud_ready: bool,
        standalone_ready: bool,
        snapshot: RuntimeSnapshot,
    }

    impl FakeProbe {
        fn ready(cloud_ready: bool, standalone_ready: bool) -> Self {
            Self {
                store_writable: true,
                cloud_ready,
                standalone_ready,
                snapshot: RuntimeSnapshot::at(
                    1_700_000_000_000,
                    Default::default(),
                    CloudStatus::default(),
                    vec![SourceStatus {
                        agent_id: None,
                        profile: String::new(),
                        status: crate::Availability::Offline,
                        conflict: false,
                        sessions: 0,
                        clients: 0,
                        last_seen_unix_ms: 0,
                        product: "codex".to_string(),
                        label: "Work".to_string(),
                        state: SourceState::Offline,
                        channels: 0,
                        watches: 0,
                        last_attached_unix_ms: None,
                        last_error: None,
                    }],
                    vec![ChannelSummary {
                        id: "channel-1".to_string(),
                        source: "codex".to_string(),
                        state: ChannelState::Closed,
                        watches: 0,
                        opened_unix_ms: 1_699_999_000_000,
                        last_activity_unix_ms: None,
                    }],
                    Vec::new(),
                    Vec::new(),
                ),
            }
        }
    }

    impl HealthProbe for FakeProbe {
        fn store_writable(&self) -> bool {
            self.store_writable
        }

        fn cloud_ready(&self) -> bool {
            self.cloud_ready
        }

        fn standalone_ready(&self) -> bool {
            self.standalone_ready
        }

        fn snapshot(&self) -> RuntimeSnapshot {
            self.snapshot.clone()
        }
    }

    #[test]
    fn readiness_requires_store_and_cloud_or_standalone() {
        let metrics = HubMetrics::new();
        assert_eq!(
            route("GET", "/readyz", &FakeProbe::ready(true, false), &metrics).status,
            200
        );
        assert_eq!(
            route("GET", "/readyz", &FakeProbe::ready(false, true), &metrics).status,
            200
        );
        assert_eq!(
            route("GET", "/readyz", &FakeProbe::ready(false, false), &metrics).status,
            503
        );

        let mut unwritable = FakeProbe::ready(true, true);
        unwritable.store_writable = false;
        assert_eq!(route("GET", "/readyz", &unwritable, &metrics).status, 503);
        assert!(!is_ready(
            unwritable.store_writable,
            unwritable.cloud_ready,
            unwritable.standalone_ready
        ));
    }

    struct CountingProbe {
        inner: FakeProbe,
        store_calls: AtomicUsize,
        cloud_calls: AtomicUsize,
        standalone_calls: AtomicUsize,
    }

    impl HealthProbe for CountingProbe {
        fn store_writable(&self) -> bool {
            self.store_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.store_writable()
        }

        fn cloud_ready(&self) -> bool {
            self.cloud_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.cloud_ready()
        }

        fn standalone_ready(&self) -> bool {
            self.standalone_calls.fetch_add(1, Ordering::SeqCst);
            self.inner.standalone_ready()
        }

        fn snapshot(&self) -> RuntimeSnapshot {
            self.inner.snapshot()
        }
    }

    #[test]
    fn readyz_samples_each_probe_once() {
        let probe = CountingProbe {
            inner: FakeProbe::ready(false, true),
            store_calls: AtomicUsize::new(0),
            cloud_calls: AtomicUsize::new(0),
            standalone_calls: AtomicUsize::new(0),
        };

        let response = route("GET", "/readyz", &probe, &HubMetrics::new());

        assert_eq!(response.status, 200);
        assert_eq!(probe.store_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.cloud_calls.load(Ordering::SeqCst), 1);
        assert_eq!(probe.standalone_calls.load(Ordering::SeqCst), 1);
    }

    #[test]
    fn metrics_scrape_refreshes_gauges_without_debug_state() {
        let probe = FakeProbe {
            store_writable: true,
            cloud_ready: true,
            standalone_ready: false,
            snapshot: RuntimeSnapshot::at(
                1_700_000_000_000,
                Default::default(),
                CloudStatus::default(),
                vec![SourceStatus {
                    agent_id: None,
                    profile: String::new(),
                    status: crate::Availability::Offline,
                    conflict: false,
                    sessions: 0,
                    clients: 0,
                    last_seen_unix_ms: 0,
                    product: "codex".to_string(),
                    label: "Work".to_string(),
                    state: SourceState::Attached,
                    channels: 1,
                    watches: 1,
                    last_attached_unix_ms: None,
                    last_error: None,
                }],
                vec![ChannelSummary {
                    id: "channel-1".to_string(),
                    source: "host".to_string(),
                    state: ChannelState::Open,
                    watches: 1,
                    opened_unix_ms: 1_699_999_000_000,
                    last_activity_unix_ms: None,
                }],
                vec![WatchSummary {
                    id: "watch-1".to_string(),
                    channel: "channel-1".to_string(),
                    source: "host".to_string(),
                    state: WatchState::Active,
                    replacements: 0,
                    started_unix_ms: 1_699_999_500_000,
                }],
                Vec::new(),
            ),
        };
        let metrics = HubMetrics::new();

        // A debug read alone must not mutate the gauges.
        assert_eq!(route("GET", "/debug/state", &probe, &metrics).status, 200);
        assert!(!metrics
            .render_prometheus()
            .contains("whalerein_hub_channels 1"));

        let response = route("GET", "/metrics", &probe, &metrics);
        assert_eq!(response.status, 200);
        let text = response.body;
        assert!(text.contains("whalerein_hub_channels 1"), "{text}");
        assert!(text.contains("whalerein_hub_watches 1"), "{text}");
        assert!(
            text.contains("whalerein_hub_sources_state{state=\"attached\"} 1"),
            "{text}"
        );
    }

    #[test]
    fn readiness_ignores_source_state() {
        // The fake snapshot contains only an offline source and a closed
        // channel, yet readiness is still granted.
        let probe = FakeProbe::ready(false, true);
        assert_eq!(probe.snapshot.sources[0].state, SourceState::Offline);
        assert_eq!(
            route("GET", "/readyz", &probe, &HubMetrics::new()).status,
            200
        );
    }

    #[test]
    fn health_metrics_and_debug_routes_return_expected_codes() {
        let probe = FakeProbe::ready(false, true);
        let metrics = HubMetrics::new();
        assert_eq!(route("GET", "/healthz", &probe, &metrics).status, 200);
        assert_eq!(route("GET", "/metrics", &probe, &metrics).status, 200);
        assert_eq!(route("GET", "/debug/state", &probe, &metrics).status, 200);
        assert_eq!(route("GET", "/unknown", &probe, &metrics).status, 404);
        assert_eq!(route("POST", "/healthz", &probe, &metrics).status, 405);
    }

    #[test]
    fn diagnostics_scrapes_omit_identity_values() {
        let mut probe = FakeProbe::ready(false, true);
        probe.snapshot.cloud.authority = Some("account-private:workspace-private".into());
        probe.snapshot.sources[0].agent_id = Some("agent-private".into());
        probe.snapshot.sources[0].label = "Studio Private".into();
        probe.snapshot.sources[0].profile = "profile-private".into();
        probe.snapshot.channels[0].id = "device-channel-private".into();
        let metrics = HubMetrics::new();
        for path in ["/debug/state", "/metrics"] {
            let response = route("GET", path, &probe, &metrics);
            assert_eq!(response.status, 200);
            for secret in [
                "account-private",
                "workspace-private",
                "agent-private",
                "Studio Private",
                "profile-private",
                "device-channel-private",
            ] {
                assert!(!response.body.contains(secret), "{path} exposed {secret}");
            }
        }
    }

    #[tokio::test]
    async fn server_binds_an_ephemeral_loopback_port_and_serves() {
        let _lock = METRICS_ADDR_LOCK.lock().await;
        let _env = MetricsAddrEnv::set(None);
        let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::ready(false, true));
        let server = HealthServer::start(probe, Arc::new(HubMetrics::new()))
            .await
            .expect("health server starts");
        let address = server.local_addr();
        assert!(address.ip().is_loopback());
        assert_ne!(address.port(), 0);

        let (status, body) = fetch(
            address,
            "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("\"ok\""));

        let (status, body) = fetch(
            address,
            "GET /readyz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("\"ready\""));

        let (status, body) = fetch(
            address,
            "GET /debug/state HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("\"schema_version\""));

        server.shutdown().await;
    }

    #[tokio::test]
    async fn loopback_listener_serves_complete_requests_and_closes_on_shutdown() {
        let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::ready(false, true));
        let server = HealthServer::start_bound(
            SocketAddr::from((Ipv4Addr::LOCALHOST, 0)),
            probe,
            Arc::new(HubMetrics::new()),
        )
        .await
        .unwrap();
        let address = server.local_addr();

        let (status, body) = fetch(address, "GET /healthz?probe=fixture HTTP/1.1\r\n\r\n").await;
        assert_eq!(status, 200);
        assert_eq!(
            serde_json::from_str::<serde_json::Value>(&body).unwrap()["status"],
            "ok"
        );
        assert_eq!(fetch(address, "GET /healthz\r\n\r\n").await.0, 400);
        assert_eq!(fetch(address, "GET /healthz HTTP/2.0\r\n\r\n").await.0, 400);
        assert_eq!(
            fetch(address, "HEAD /healthz HTTP/1.1\r\n\r\n").await.0,
            405
        );

        let mut client = TcpStream::connect(address).await.unwrap();
        client
            .write_all(b"GET /healthz HTTP/1.1\r\n")
            .await
            .unwrap();
        tokio::time::timeout(REQUEST_TIMEOUT, server.shutdown())
            .await
            .expect("shutdown waits for accepted task cleanup");
        let mut response = Vec::new();
        let closed =
            tokio::time::timeout(Duration::from_secs(1), client.read_to_end(&mut response))
                .await
                .expect("an unfinished request cannot outlive server shutdown");
        assert!(
            closed.is_ok()
                || closed.is_err_and(|error| error.kind() == io::ErrorKind::ConnectionReset)
        );
        assert!(response.is_empty());
    }

    #[tokio::test]
    async fn embedded_metrics_does_not_listen_without_configuration() {
        let _lock = METRICS_ADDR_LOCK.lock().await;
        let _env = MetricsAddrEnv::set(None);
        let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::ready(false, true));
        let metrics = Arc::new(HubMetrics::new());
        assert!(
            HealthServer::start_if_configured(probe.clone(), metrics.clone())
                .await
                .unwrap()
                .is_none()
        );

        let error =
            HealthServer::start_bound(SocketAddr::from((Ipv4Addr::UNSPECIFIED, 0)), probe, metrics)
                .await
                .err()
                .expect("the bound address must be loopback");
        assert_eq!(error.kind(), io::ErrorKind::AddrNotAvailable);
    }

    #[test]
    fn metrics_addr_accepts_only_a_loopback_bind() {
        assert_eq!(metrics_bind_addr(None), Ok(None));
        assert_eq!(metrics_bind_addr(Some("   ")), Ok(None));
        assert_eq!(
            metrics_bind_addr(Some(" 127.0.0.1:9464 ")),
            Ok(Some(SocketAddr::from(([127, 0, 0, 1], 9464))))
        );
        assert_eq!(
            metrics_bind_addr(Some("[::1]:9464")),
            Ok(Some(SocketAddr::from(([0, 0, 0, 0, 0, 0, 0, 1], 9464))))
        );
        assert!(metrics_bind_addr(Some("0.0.0.0:9464")).is_err());
        assert!(metrics_bind_addr(Some("192.0.2.10:9464")).is_err());
        assert!(metrics_bind_addr(Some("localhost:9464")).is_err());
    }

    #[tokio::test]
    async fn documented_metrics_addr_binds_the_configured_loopback_port() {
        let _lock = METRICS_ADDR_LOCK.lock().await;
        // Reserve a free loopback port, then release it so the server can bind
        // the exact fixed port the operator would configure.
        let reserved = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
            .await
            .expect("reserve a loopback port");
        let port = reserved.local_addr().unwrap().port();
        drop(reserved);
        let _env = MetricsAddrEnv::set(Some(&format!("127.0.0.1:{port}")));

        let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::ready(false, true));
        let server = HealthServer::start(probe, Arc::new(HubMetrics::new()))
            .await
            .expect("health server binds the documented address");
        assert_eq!(
            server.local_addr(),
            SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
            "WHALEREIN_HUB_METRICS_ADDR must pin the fixed loopback port"
        );

        let (status, body) = fetch(
            server.local_addr(),
            "GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        assert!(body.contains("whalerein_hub_sources_state"), "{body}");

        // The fixed address is still one surface: readiness uses the same port.
        let (status, _) = fetch(
            server.local_addr(),
            "GET /healthz HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n",
        )
        .await;
        assert_eq!(status, 200);
        server.shutdown().await;
    }

    #[tokio::test]
    async fn a_non_loopback_metrics_addr_fails_the_listener() {
        let _lock = METRICS_ADDR_LOCK.lock().await;
        let _env = MetricsAddrEnv::set(Some("0.0.0.0:0"));
        let probe: Arc<dyn HealthProbe> = Arc::new(FakeProbe::ready(false, true));
        let error = HealthServer::start(probe, Arc::new(HubMetrics::new()))
            .await
            .err()
            .expect("a public bind is rejected");
        assert_eq!(error.kind(), io::ErrorKind::InvalidInput);
    }

    /// Two mutually exclusive snapshots. A coherent scrape must report either
    /// the ready/zero-channel/one-watch snapshot or the disabled/one-channel/
    /// zero-watch snapshot, never a mixture.
    struct AlternatingProbe {
        next: AtomicUsize,
    }

    impl HealthProbe for AlternatingProbe {
        fn store_writable(&self) -> bool {
            true
        }

        fn cloud_ready(&self) -> bool {
            false
        }

        fn standalone_ready(&self) -> bool {
            true
        }

        fn snapshot(&self) -> RuntimeSnapshot {
            let even = self.next.fetch_add(1, Ordering::SeqCst).is_multiple_of(2);
            if even {
                RuntimeSnapshot::at(
                    1,
                    Default::default(),
                    CloudStatus::default(),
                    Vec::new(),
                    vec![ChannelSummary {
                        id: "channel-1".into(),
                        source: "host".into(),
                        state: ChannelState::Open,
                        watches: 0,
                        opened_unix_ms: 1,
                        last_activity_unix_ms: Some(1),
                    }],
                    Vec::new(),
                    Vec::new(),
                )
            } else {
                RuntimeSnapshot::at(
                    1,
                    Default::default(),
                    CloudStatus {
                        state: CloudState::Ready,
                        ..Default::default()
                    },
                    Vec::new(),
                    Vec::new(),
                    vec![WatchSummary {
                        id: "watch-1".into(),
                        channel: "channel-1".into(),
                        source: "host".into(),
                        state: WatchState::Active,
                        replacements: 0,
                        started_unix_ms: 1,
                    }],
                    Vec::new(),
                )
            }
        }
    }

    fn gauge(body: &str, name: &str) -> u64 {
        body.lines()
            .filter(|line| !line.starts_with('#'))
            .find_map(|line| {
                let (metric, value) = line.split_once(' ')?;
                (metric == name).then(|| value.parse().expect("gauge value"))
            })
            .unwrap_or_else(|| panic!("missing {name} in {body}"))
    }

    #[test]
    fn concurrent_metrics_scrapes_report_one_coherent_snapshot() {
        let probe: Arc<dyn HealthProbe> = Arc::new(AlternatingProbe {
            next: AtomicUsize::new(0),
        });
        let metrics = Arc::new(HubMetrics::new());
        let mut workers = Vec::new();
        for _ in 0..8 {
            let probe = Arc::clone(&probe);
            let metrics = Arc::clone(&metrics);
            workers.push(std::thread::spawn(move || {
                let mut torn = 0usize;
                for _ in 0..200 {
                    let body = route("GET", "/metrics", probe.as_ref(), metrics.as_ref()).body;
                    let channels = gauge(&body, "whalerein_hub_channels");
                    let watches = gauge(&body, "whalerein_hub_watches");
                    let ready = body
                        .lines()
                        .any(|line| line == "whalerein_hub_cloud_state{state=\"ready\"} 1");
                    let disabled = body
                        .lines()
                        .any(|line| line == "whalerein_hub_cloud_state{state=\"disabled\"} 1");
                    let coherent = (channels == 1 && watches == 0 && disabled && !ready)
                        || (channels == 0 && watches == 1 && ready && !disabled);
                    if !coherent {
                        torn += 1;
                    }
                }
                torn
            }));
        }
        let torn: usize = workers
            .into_iter()
            .map(|worker| worker.join().expect("worker joins"))
            .sum();
        assert_eq!(torn, 0, "{torn} scrapes mixed two snapshots");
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
