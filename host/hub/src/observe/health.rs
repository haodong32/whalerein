//! Loopback-only health and debug HTTP server.
//!
//! The server binds `127.0.0.1:0` (an ephemeral loopback port) and exposes four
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
use tokio::task::JoinHandle;

use crate::observe::metrics::HubMetrics;
use crate::runtime::RuntimeSnapshot;

const MAX_REQUEST_BYTES: usize = 16 * 1024;
const REQUEST_TIMEOUT: Duration = Duration::from_secs(2);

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
    /// Bind an ephemeral loopback port and serve until shutdown.
    pub async fn start(probe: Arc<dyn HealthProbe>, metrics: Arc<HubMetrics>) -> io::Result<Self> {
        let listener = TcpListener::bind((Ipv4Addr::LOCALHOST, 0)).await?;
        let addr = listener.local_addr()?;
        if !addr.ip().is_loopback() {
            return Err(io::Error::new(
                io::ErrorKind::AddrNotAvailable,
                "health server must bind a loopback address",
            ));
        }
        let (shutdown, mut shutdown_rx) = watch::channel(false);
        let task = tokio::spawn(async move {
            loop {
                tokio::select! {
                    changed = shutdown_rx.changed() => {
                        if changed.is_err() || *shutdown_rx.borrow() {
                            break;
                        }
                    }
                    accepted = listener.accept() => {
                        match accepted {
                            Ok((stream, _)) => {
                                tokio::spawn(handle_connection(stream, probe.clone(), metrics.clone()));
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
    let _ = stream.write_all(&response.into_bytes()).await;
    let _ = stream.shutdown().await;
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
            // Gauge freshness does not depend on `/debug/state` having been
            // scraped first: sample the canonical snapshot here and update the
            // gauges from it. The debug route remains a pure read.
            metrics.observe_snapshot(&probe.snapshot());
            HttpResponse::new(
                200,
                "text/plain; version=0.0.4; charset=utf-8",
                metrics.render_prometheus(),
            )
        }
        "/debug/state" => match probe.snapshot().to_json_pretty() {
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::runtime::{
        ChannelState, ChannelSummary, CloudStatus, RuntimeSnapshot, SourceState, SourceStatus,
        WatchState, WatchSummary,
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

    #[tokio::test]
    async fn server_binds_an_ephemeral_loopback_port_and_serves() {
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
