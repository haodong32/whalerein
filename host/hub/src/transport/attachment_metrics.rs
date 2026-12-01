//! Process-lifetime attachment metrics and a loopback Prometheus endpoint.
//!
//! The Host has no metrics registry dependency, so this module owns a small set
//! of atomic counters and renders Prometheus text. Names and label values match
//! `tools/e2e/attachment-cos/host-metrics-contract.md`; no label ever carries a
//! host, device, session, attachment, object id, provider key or URL.

use std::sync::atomic::{AtomicI64, AtomicU64, Ordering};
use std::sync::Arc;

use tokio::io::{AsyncReadExt, AsyncWriteExt};
use tokio::net::TcpListener;

/// Attachment counters rendered at `/metrics`.
#[derive(Debug, Default)]
pub struct AttachmentMetrics {
    cache_hits: AtomicU64,
    cache_misses: AtomicU64,
    verify_found: AtomicU64,
    verify_missing: AtomicU64,
    verify_error: AtomicU64,
    reuploads: AtomicU64,
    upload_failures: AtomicU64,
    upload_failures_transport: AtomicU64,
    upload_failures_rejected: AtomicU64,
    ttl_evictions: AtomicU64,
    flights: AtomicI64,
}

impl AttachmentMetrics {
    pub fn cache_hit(&self) {
        self.cache_hits.fetch_add(1, Ordering::Relaxed);
    }

    pub fn cache_miss(&self) {
        self.cache_misses.fetch_add(1, Ordering::Relaxed);
    }

    pub fn verify_found(&self) {
        self.verify_found.fetch_add(1, Ordering::Relaxed);
    }

    pub fn verify_missing(&self) {
        self.verify_missing.fetch_add(1, Ordering::Relaxed);
    }

    pub fn verify_error(&self) {
        self.verify_error.fetch_add(1, Ordering::Relaxed);
    }

    pub fn reupload(&self) {
        self.reuploads.fetch_add(1, Ordering::Relaxed);
    }

    pub fn upload_failure(&self, reason: UploadFailureReason) {
        self.upload_failures.fetch_add(1, Ordering::Relaxed);
        match reason {
            UploadFailureReason::Transport => {
                self.upload_failures_transport
                    .fetch_add(1, Ordering::Relaxed);
            }
            UploadFailureReason::Rejected => {
                self.upload_failures_rejected
                    .fetch_add(1, Ordering::Relaxed);
            }
        }
    }

    pub fn ttl_evictions(&self, count: u64) {
        self.ttl_evictions.fetch_add(count, Ordering::Relaxed);
    }

    pub fn flight_started(&self) {
        self.flights.fetch_add(1, Ordering::Relaxed);
    }

    pub fn flight_finished(&self) {
        self.flights.fetch_sub(1, Ordering::Relaxed);
    }

    /// Prometheus text exposition.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let metric = |out: &mut String, name: &str, kind: &str, help: &str, value: u64| {
            out.push_str(&format!("# HELP {name} {help}\n# TYPE {name} {kind}\n"));
            out.push_str(&format!("{name} {value}\n"));
        };
        metric(
            &mut out,
            "whalerein_hub_attachment_cache_hits_total",
            "counter",
            "Attachment opens served from the durable cache.",
            self.cache_hits.load(Ordering::Relaxed),
        );
        metric(
            &mut out,
            "whalerein_hub_attachment_cache_misses_total",
            "counter",
            "Attachment opens that spooled and uploaded a new object.",
            self.cache_misses.load(Ordering::Relaxed),
        );
        out.push_str(
            "# HELP whalerein_hub_attachment_verify_total Provider verify attempts for cache hits.\n",
        );
        out.push_str("# TYPE whalerein_hub_attachment_verify_total counter\n");
        out.push_str(&format!(
            "whalerein_hub_attachment_verify_total{{result=\"found\"}} {}\n",
            self.verify_found.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "whalerein_hub_attachment_verify_total{{result=\"missing\"}} {}\n",
            self.verify_missing.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "whalerein_hub_attachment_verify_total{{result=\"error\"}} {}\n",
            self.verify_error.load(Ordering::Relaxed)
        ));
        metric(
            &mut out,
            "whalerein_hub_attachment_reuploads_total",
            "counter",
            "Cache entries invalidated and replaced by a new upload.",
            self.reuploads.load(Ordering::Relaxed),
        );
        metric(
            &mut out,
            "whalerein_hub_attachment_upload_failures_total",
            "counter",
            "Attachment spool, reserve, upload or finish failures.",
            self.upload_failures.load(Ordering::Relaxed),
        );
        out.push_str("# HELP whalerein_hub_attachment_upload_failure_reasons_total Upload failure classes.\n");
        out.push_str("# TYPE whalerein_hub_attachment_upload_failure_reasons_total counter\n");
        out.push_str(&format!(
            "whalerein_hub_attachment_upload_failure_reasons_total{{reason=\"transport\"}} {}\n",
            self.upload_failures_transport.load(Ordering::Relaxed)
        ));
        out.push_str(&format!(
            "whalerein_hub_attachment_upload_failure_reasons_total{{reason=\"rejected\"}} {}\n",
            self.upload_failures_rejected.load(Ordering::Relaxed)
        ));
        metric(
            &mut out,
            "whalerein_hub_attachment_ttl_evictions_total",
            "counter",
            "Expired attachment cache rows removed by maintenance.",
            self.ttl_evictions.load(Ordering::Relaxed),
        );
        out.push_str(
            "# HELP whalerein_hub_attachment_flights Attachment materializations currently in flight.\n",
        );
        out.push_str("# TYPE whalerein_hub_attachment_flights gauge\n");
        out.push_str(&format!(
            "whalerein_hub_attachment_flights {}\n",
            self.flights.load(Ordering::Relaxed)
        ));
        out
    }
}

/// Bounded upload failure classes exposed as a label.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum UploadFailureReason {
    Transport,
    Rejected,
}

/// Only a loopback listener may serve metrics.
pub fn is_loopback_addr(addr: &str) -> bool {
    let host = if let Some(rest) = addr.strip_prefix('[') {
        rest.split(']').next().unwrap_or_default()
    } else {
        addr.rsplit_once(':').map(|(host, _)| host).unwrap_or(addr)
    };
    matches!(host, "127.0.0.1" | "localhost" | "::1")
}

/// Serve `/metrics` on an already-bound listener until the process exits.
pub async fn serve_metrics(listener: TcpListener, metrics: Arc<AttachmentMetrics>) {
    loop {
        let Ok((mut stream, _)) = listener.accept().await else {
            return;
        };
        let metrics = Arc::clone(&metrics);
        tokio::spawn(async move {
            let mut request = [0u8; 2048];
            let Ok(read) = stream.read(&mut request).await else {
                return;
            };
            let request = String::from_utf8_lossy(&request[..read]);
            let path = request
                .lines()
                .next()
                .and_then(|line| line.split_whitespace().nth(1))
                .unwrap_or_default();
            let (status, body) = if path == "/metrics" {
                ("200 OK", metrics.render())
            } else {
                ("404 Not Found", String::new())
            };
            let response = format!(
                "HTTP/1.1 {status}\r\ncontent-type: text/plain; version=0.0.4\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            let _ = stream.write_all(response.as_bytes()).await;
            let _ = stream.shutdown().await;
        });
    }
}

/// Bind and serve one configured address. A bind failure is logged and ignored.
pub async fn serve_metrics_at(addr: &str, metrics: Arc<AttachmentMetrics>) {
    if !is_loopback_addr(addr) {
        eprintln!("attachment metrics address is not loopback; refusing to bind");
        return;
    }
    match TcpListener::bind(addr).await {
        Ok(listener) => serve_metrics(listener, metrics).await,
        Err(error) => eprintln!("attachment metrics listener failed: {error}"),
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn render_uses_the_contract_names_and_bounded_labels() {
        let metrics = AttachmentMetrics::default();
        metrics.cache_hit();
        metrics.cache_miss();
        metrics.verify_found();
        metrics.verify_missing();
        metrics.verify_error();
        metrics.reupload();
        metrics.upload_failure(UploadFailureReason::Rejected);
        metrics.upload_failure(UploadFailureReason::Transport);
        metrics.flight_started();
        metrics.ttl_evictions(2);
        let text = metrics.render();
        for expected in [
            "whalerein_hub_attachment_cache_hits_total 1",
            "whalerein_hub_attachment_cache_misses_total 1",
            "whalerein_hub_attachment_verify_total{result=\"found\"} 1",
            "whalerein_hub_attachment_verify_total{result=\"missing\"} 1",
            "whalerein_hub_attachment_verify_total{result=\"error\"} 1",
            "whalerein_hub_attachment_reuploads_total 1",
            "whalerein_hub_attachment_upload_failures_total 2",
            "whalerein_hub_attachment_ttl_evictions_total 2",
            "whalerein_hub_attachment_flights 1",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
        // No identifier-shaped labels are emitted.
        assert!(!text.contains("host_id="));
        assert!(!text.contains("object_id="));
    }

    #[test]
    fn only_loopback_addresses_are_accepted() {
        assert!(is_loopback_addr("127.0.0.1:9464"));
        assert!(is_loopback_addr("localhost:9464"));
        assert!(is_loopback_addr("[::1]:9464"));
        assert!(!is_loopback_addr("0.0.0.0:9464"));
        assert!(!is_loopback_addr("10.0.0.2:9464"));
    }

    #[tokio::test]
    async fn a_non_loopback_address_is_refused_without_binding() {
        let metrics = Arc::new(AttachmentMetrics::default());
        // Returns immediately instead of binding a public interface.
        tokio::time::timeout(
            std::time::Duration::from_millis(200),
            serve_metrics_at("0.0.0.0:0", metrics),
        )
        .await
        .expect("non-loopback bind is refused");
    }

    #[tokio::test]
    async fn the_endpoint_serves_metrics_and_404s_other_paths() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let addr = listener.local_addr().unwrap();
        let metrics = Arc::new(AttachmentMetrics::default());
        metrics.cache_hit();
        tokio::spawn(serve_metrics(listener, Arc::clone(&metrics)));

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /metrics HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        let response = String::from_utf8_lossy(&response);
        assert!(response.starts_with("HTTP/1.1 200 OK"));
        assert!(response.contains("whalerein_hub_attachment_cache_hits_total 1"));

        let mut stream = tokio::net::TcpStream::connect(addr).await.unwrap();
        stream
            .write_all(b"GET /nope HTTP/1.1\r\nhost: localhost\r\n\r\n")
            .await
            .unwrap();
        let mut response = Vec::new();
        stream.read_to_end(&mut response).await.unwrap();
        assert!(String::from_utf8_lossy(&response).starts_with("HTTP/1.1 404"));
    }
}
