//! Process-lifetime counters for the Host session-alert lane included in the
//! unified Hub metrics.
//!
//! Every counter has a closed label set (`disposition`) and never carries a
//! host, route, session, event, transition, payload or device identifier.
//! Access's `session_alert_dropped_total{reason}` only observes signals that
//! reached Access; these counters make the Host-side retention, replay and loss
//! visible.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicU64, Ordering};

/// Host-side session-alert dispositions rendered at `/metrics`.
///
/// * `retained` — the alert monitor buffered a connected transition the
///   current outbox refused (full or closing), matching the 64-entry pending
///   buffer.
/// * `carried` — the transport moved an alert queued in a recycled outbox (or
///   dequeued while an overflow was pending) into its 512-entry recycle buffer.
/// * `replayed` — a retained or carried transition was handed to a replacement
///   connection's writer.
/// * `dropped` — a transition was lost: the oldest entry was evicted from a
///   full bounded buffer, or the signal was observed while no outbox was
///   installed (transport gap).
///
/// A transition can move through more than one stage (retained → carried →
/// replayed); each stage increments its own counter once.
#[derive(Debug, Default)]
pub struct AlertMetrics {
    retained: AtomicU64,
    carried: AtomicU64,
    replayed: AtomicU64,
    dropped: AtomicU64,
    target_refresh_failures: AtomicU64,
}

impl AlertMetrics {
    /// The monitor buffered a connected transition the current outbox refused.
    pub fn record_retained(&self) {
        self.retained.fetch_add(1, Ordering::Relaxed);
    }

    /// The transport buffered a queued or refused transition for the
    /// replacement connection.
    pub fn record_carried(&self) {
        self.carried.fetch_add(1, Ordering::Relaxed);
    }

    /// A retained or carried transition was handed to a replacement connection.
    pub fn record_replayed(&self) {
        self.replayed.fetch_add(1, Ordering::Relaxed);
    }

    /// A transition was lost to a bounded buffer eviction or a transport gap.
    pub fn record_dropped(&self) {
        self.dropped.fetch_add(1, Ordering::Relaxed);
    }

    /// The monitor could not read the eligible-session list for one tick.
    pub fn record_target_refresh_failure(&self) {
        self.target_refresh_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn retained_total(&self) -> u64 {
        self.retained.load(Ordering::Relaxed)
    }

    pub fn carried_total(&self) -> u64 {
        self.carried.load(Ordering::Relaxed)
    }

    pub fn replayed_total(&self) -> u64 {
        self.replayed.load(Ordering::Relaxed)
    }

    pub fn dropped_total(&self) -> u64 {
        self.dropped.load(Ordering::Relaxed)
    }

    pub fn target_refresh_failures_total(&self) -> u64 {
        self.target_refresh_failures.load(Ordering::Relaxed)
    }

    /// Prometheus text exposition.
    pub fn render(&self) -> String {
        let mut out = String::new();
        let _ = writeln!(
            out,
            "# HELP whalerein_hub_session_alerts_total Host-side session-alert transition dispositions."
        );
        let _ = writeln!(out, "# TYPE whalerein_hub_session_alerts_total counter");
        for (disposition, value) in [
            ("retained", self.retained_total()),
            ("carried", self.carried_total()),
            ("replayed", self.replayed_total()),
            ("dropped", self.dropped_total()),
        ] {
            let _ = writeln!(
                out,
                "whalerein_hub_session_alerts_total{{disposition=\"{disposition}\"}} {value}"
            );
        }
        let _ = writeln!(
            out,
            "# HELP whalerein_hub_session_alert_target_refresh_failures_total Session-alert monitor eligible-session reads that failed."
        );
        let _ = writeln!(
            out,
            "# TYPE whalerein_hub_session_alert_target_refresh_failures_total counter"
        );
        let _ = writeln!(
            out,
            "whalerein_hub_session_alert_target_refresh_failures_total {}",
            self.target_refresh_failures_total()
        );
        out
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn counters_render_with_closed_disposition_labels() {
        let metrics = AlertMetrics::default();
        metrics.record_retained();
        metrics.record_retained();
        metrics.record_carried();
        metrics.record_replayed();
        metrics.record_dropped();
        metrics.record_target_refresh_failure();
        let text = metrics.render();
        assert!(text.contains("whalerein_hub_session_alerts_total{disposition=\"retained\"} 2"));
        assert!(text.contains("whalerein_hub_session_alerts_total{disposition=\"carried\"} 1"));
        assert!(text.contains("whalerein_hub_session_alerts_total{disposition=\"replayed\"} 1"));
        assert!(text.contains("whalerein_hub_session_alerts_total{disposition=\"dropped\"} 1"));
        assert!(text.contains("whalerein_hub_session_alert_target_refresh_failures_total 1"));
        assert!(!text.contains("host_id"));
        assert!(!text.contains("route_key"));
        assert!(!text.contains("event_id"));
        assert!(!text.contains("device"));
    }
}
