//! Hub metrics with a fixed label set.
//!
//! Every metric is an atomic counter or gauge. Label values come from closed
//! enums only: there is no device, session, source, path or trace label. That
//! keeps Prometheus cardinality bounded by the code, not by runtime data.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::time::Instant;

use crate::runtime::{CloudState, SourceState};
use crate::types::{ExecutionOutcome, OperationKind};

/// Operation kinds exposed as the `kind` label. Any future or unknown kind is
/// folded into `other`.
pub const OPERATION_KINDS: [&str; 21] = [
    "list_instances",
    "list_sessions",
    "create_session",
    "read_history",
    "read_state",
    "watch",
    "send",
    "interrupt",
    "fork",
    "list_models",
    "set_model",
    "approve",
    "answer_question",
    "queue_list",
    "queue_edit",
    "queue_remove",
    "queue_promote",
    "attachment_open",
    "attachment_pull",
    "attachment_close",
    "other",
];

/// Operation outcomes exposed as the `outcome` label.
pub const OPERATION_OUTCOMES: [&str; 5] = ["confirmed", "rejected", "unknown", "denied", "failed"];

const OTHER_KIND: usize = OPERATION_KINDS.len() - 1;

/// Terminal outcome of one Host operation.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
#[repr(usize)]
pub enum OperationOutcome {
    Confirmed = 0,
    Rejected = 1,
    Unknown = 2,
    Denied = 3,
    Failed = 4,
}

impl OperationOutcome {
    pub fn as_str(self) -> &'static str {
        OPERATION_OUTCOMES[self as usize]
    }

    pub fn from_execution(outcome: &ExecutionOutcome) -> Self {
        match outcome {
            ExecutionOutcome::Confirmed(_) => Self::Confirmed,
            ExecutionOutcome::Rejected { .. } => Self::Rejected,
            ExecutionOutcome::Unknown { .. } => Self::Unknown,
        }
    }
}

/// One-hot cloud states, in a fixed order.
const CLOUD_STATES: [CloudState; 5] = [
    CloudState::Disabled,
    CloudState::Connecting,
    CloudState::Ready,
    CloudState::Degraded,
    CloudState::Stopped,
];

/// One-hot source states, in a fixed order.
const SOURCE_STATES: [SourceState; 5] = [
    SourceState::Attached,
    SourceState::Connecting,
    SourceState::Offline,
    SourceState::Failed,
    SourceState::Stale,
];

/// Process-wide Hub metrics. Share it with `Arc`.
pub struct HubMetrics {
    started_at: Instant,
    cloud_state: AtomicU8,
    cloud_reconnects: AtomicU64,
    cloud_last_ready_unix_ms: AtomicI64,
    source_states: [AtomicU64; 5],
    adapter_attach_failures: AtomicU64,
    channels: AtomicU64,
    watches: AtomicU64,
    watch_replacements: AtomicU64,
    operations: [AtomicU64; OPERATION_KINDS.len() * OPERATION_OUTCOMES.len()],
    recent_errors: AtomicU64,
    errors_total: AtomicU64,
}

impl HubMetrics {
    pub fn new() -> Self {
        Self {
            started_at: Instant::now(),
            cloud_state: AtomicU8::new(cloud_index(CloudState::Disabled) as u8),
            cloud_reconnects: AtomicU64::new(0),
            cloud_last_ready_unix_ms: AtomicI64::new(0),
            source_states: std::array::from_fn(|_| AtomicU64::new(0)),
            adapter_attach_failures: AtomicU64::new(0),
            channels: AtomicU64::new(0),
            watches: AtomicU64::new(0),
            watch_replacements: AtomicU64::new(0),
            operations: std::array::from_fn(|_| AtomicU64::new(0)),
            recent_errors: AtomicU64::new(0),
            errors_total: AtomicU64::new(0),
        }
    }

    pub fn uptime_seconds(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    pub fn set_cloud_state(&self, state: CloudState) {
        self.cloud_state
            .store(cloud_index(state) as u8, Ordering::Relaxed);
    }

    pub fn cloud_state(&self) -> CloudState {
        CLOUD_STATES[self.cloud_state.load(Ordering::Relaxed) as usize % CLOUD_STATES.len()]
    }

    pub fn record_cloud_reconnect(&self) {
        self.cloud_reconnects.fetch_add(1, Ordering::Relaxed);
    }

    pub fn cloud_reconnects(&self) -> u64 {
        self.cloud_reconnects.load(Ordering::Relaxed)
    }

    pub fn mark_cloud_ready(&self, at_unix_ms: i64) {
        self.cloud_last_ready_unix_ms
            .store(at_unix_ms, Ordering::Relaxed);
    }

    pub fn cloud_last_ready_unix_ms(&self) -> Option<i64> {
        match self.cloud_last_ready_unix_ms.load(Ordering::Relaxed) {
            value if value > 0 => Some(value),
            _ => None,
        }
    }

    /// Replace the count of sources currently in one state.
    pub fn set_source_count(&self, state: SourceState, count: u64) {
        self.source_states[source_index(state)].store(count, Ordering::Relaxed);
    }

    pub fn record_adapter_attach_failure(&self) {
        self.adapter_attach_failures.fetch_add(1, Ordering::Relaxed);
    }

    pub fn set_channels(&self, channels: u64) {
        self.channels.store(channels, Ordering::Relaxed);
    }

    pub fn set_watches(&self, watches: u64) {
        self.watches.store(watches, Ordering::Relaxed);
    }

    pub fn record_watch_replacement(&self) {
        self.watch_replacements.fetch_add(1, Ordering::Relaxed);
    }

    /// Record one operation outcome. Unknown kinds fold into `other`.
    pub fn record_operation(&self, kind: &OperationKind, outcome: OperationOutcome) {
        let slot = operation_index(kind) * OPERATION_OUTCOMES.len() + outcome as usize;
        self.operations[slot].fetch_add(1, Ordering::Relaxed);
    }

    /// Record one diagnostic error: increments both the total and the current
    /// recent-error gauge.
    pub fn record_error(&self) {
        self.errors_total.fetch_add(1, Ordering::Relaxed);
        self.recent_errors.fetch_add(1, Ordering::Relaxed);
    }

    /// Set the recent-error gauge explicitly, usually from the diagnostics ring
    /// length after an eviction.
    pub fn set_recent_errors(&self, errors: u64) {
        self.recent_errors.store(errors, Ordering::Relaxed);
    }

    pub fn errors_total(&self) -> u64 {
        self.errors_total.load(Ordering::Relaxed)
    }

    /// Render Prometheus text exposition format.
    ///
    /// Labels are restricted to `state`, `kind` and `outcome`, all from closed
    /// enums. Never add a device, session, trace, source or path label here.
    pub fn render_prometheus(&self) -> String {
        let mut text = String::with_capacity(8 * 1024);

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_uptime_seconds Seconds since the Hub runtime started."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_uptime_seconds gauge");
        let _ = writeln!(
            text,
            "whalerein_hub_uptime_seconds {:.3}",
            self.uptime_seconds()
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_cloud_state Cloud connection state (one-hot)."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_cloud_state gauge");
        let current_cloud = self.cloud_state.load(Ordering::Relaxed) as usize;
        for (index, state) in CLOUD_STATES.iter().enumerate() {
            let _ = writeln!(
                text,
                "whalerein_hub_cloud_state{{state=\"{}\"}} {}",
                state.as_str(),
                u8::from(index == current_cloud)
            );
        }

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_cloud_reconnects_total Cloud relay reconnect attempts."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_cloud_reconnects_total counter");
        let _ = writeln!(
            text,
            "whalerein_hub_cloud_reconnects_total {}",
            self.cloud_reconnects.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_cloud_last_ready_timestamp_seconds Unix time of the last Cloud readiness transition."
        );
        let _ = writeln!(
            text,
            "# TYPE whalerein_hub_cloud_last_ready_timestamp_seconds gauge"
        );
        let last_ready = self.cloud_last_ready_unix_ms.load(Ordering::Relaxed);
        let _ = writeln!(
            text,
            "whalerein_hub_cloud_last_ready_timestamp_seconds {:.3}",
            if last_ready > 0 {
                last_ready as f64 / 1000.0
            } else {
                0.0
            }
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_sources_state Source instances by state."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_sources_state gauge");
        for (index, state) in SOURCE_STATES.iter().enumerate() {
            let _ = writeln!(
                text,
                "whalerein_hub_sources_state{{state=\"{}\"}} {}",
                state.as_str(),
                self.source_states[index].load(Ordering::Relaxed)
            );
        }

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_adapter_attach_failures_total Adapter attach failures."
        );
        let _ = writeln!(
            text,
            "# TYPE whalerein_hub_adapter_attach_failures_total counter"
        );
        let _ = writeln!(
            text,
            "whalerein_hub_adapter_attach_failures_total {}",
            self.adapter_attach_failures.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_channels Currently open device channels."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_channels gauge");
        let _ = writeln!(
            text,
            "whalerein_hub_channels {}",
            self.channels.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_watches Currently active watches."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_watches gauge");
        let _ = writeln!(
            text,
            "whalerein_hub_watches {}",
            self.watches.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_watch_replacements_total Watch baseline replacements."
        );
        let _ = writeln!(
            text,
            "# TYPE whalerein_hub_watch_replacements_total counter"
        );
        let _ = writeln!(
            text,
            "whalerein_hub_watch_replacements_total {}",
            self.watch_replacements.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_operations_total Host operations by kind and outcome."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_operations_total counter");
        for (kind_index, kind) in OPERATION_KINDS.iter().enumerate() {
            for (outcome_index, outcome) in OPERATION_OUTCOMES.iter().enumerate() {
                let value = self.operations[kind_index * OPERATION_OUTCOMES.len() + outcome_index]
                    .load(Ordering::Relaxed);
                let _ = writeln!(
                    text,
                    "whalerein_hub_operations_total{{kind=\"{kind}\",outcome=\"{outcome}\"}} {value}"
                );
            }
        }

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_recent_errors Recent diagnostic errors retained in the ring."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_recent_errors gauge");
        let _ = writeln!(
            text,
            "whalerein_hub_recent_errors {}",
            self.recent_errors.load(Ordering::Relaxed)
        );

        let _ = writeln!(
            text,
            "# HELP whalerein_hub_errors_total Diagnostic errors observed since start."
        );
        let _ = writeln!(text, "# TYPE whalerein_hub_errors_total counter");
        let _ = writeln!(
            text,
            "whalerein_hub_errors_total {}",
            self.errors_total.load(Ordering::Relaxed)
        );

        text
    }
}

impl Default for HubMetrics {
    fn default() -> Self {
        Self::new()
    }
}

fn cloud_index(state: CloudState) -> usize {
    match state {
        CloudState::Disabled => 0,
        CloudState::Connecting => 1,
        CloudState::Ready => 2,
        CloudState::Degraded => 3,
        CloudState::Stopped => 4,
    }
}

fn source_index(state: SourceState) -> usize {
    match state {
        SourceState::Attached => 0,
        SourceState::Connecting => 1,
        SourceState::Offline => 2,
        SourceState::Failed => 3,
        SourceState::Stale => 4,
    }
}

fn operation_index(kind: &OperationKind) -> usize {
    match kind {
        OperationKind::ListInstances => 0,
        OperationKind::ListSessions => 1,
        OperationKind::CreateSession => 2,
        OperationKind::ReadHistory => 3,
        OperationKind::ReadState => 4,
        OperationKind::Watch => 5,
        OperationKind::Send => 6,
        OperationKind::Interrupt => 7,
        OperationKind::Fork => 8,
        OperationKind::ListModels => 9,
        OperationKind::SetModel => 10,
        OperationKind::Approve => 11,
        OperationKind::AnswerQuestion => 12,
        OperationKind::QueueList => 13,
        OperationKind::QueueEdit => 14,
        OperationKind::QueueRemove => 15,
        OperationKind::QueuePromote => 16,
        OperationKind::AttachmentOpen => 17,
        OperationKind::AttachmentPull => 18,
        OperationKind::AttachmentClose => 19,
        OperationKind::Unknown(_) => OTHER_KIND,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use std::collections::BTreeSet;

    fn allowed_kinds() -> BTreeSet<&'static str> {
        OPERATION_KINDS.into_iter().collect()
    }

    fn allowed_outcomes() -> BTreeSet<&'static str> {
        OPERATION_OUTCOMES.into_iter().collect()
    }

    #[test]
    fn metrics_labels_stay_within_the_fixed_cardinality() {
        let metrics = HubMetrics::new();
        for index in 0..1_000 {
            metrics.record_operation(
                &OperationKind::Unknown(format!("device-{index}-session-{index}")),
                OperationOutcome::Failed,
            );
        }
        metrics.record_operation(&OperationKind::Send, OperationOutcome::Confirmed);
        metrics.record_operation(&OperationKind::Watch, OperationOutcome::Denied);

        let text = metrics.render_prometheus();
        assert!(!text.contains("device-"));
        assert!(!text.contains("session-"));
        assert!(!text.contains("device=\""));
        assert!(!text.contains("session=\""));

        let mut operation_series = 0;
        for line in text.lines().filter(|line| !line.starts_with('#')) {
            if let Some(labels) = line
                .split_once('{')
                .and_then(|(_, rest)| rest.split_once('}'))
            {
                for label in labels.0.split(',') {
                    let (key, value) = label.split_once('=').expect("label has a value");
                    let value = value.trim_matches('"');
                    match key {
                        "kind" => assert!(allowed_kinds().contains(value), "kind {value}"),
                        "outcome" => {
                            assert!(allowed_outcomes().contains(value), "outcome {value}")
                        }
                        "state" => assert!(
                            CLOUD_STATES.iter().any(|state| state.as_str() == value)
                                || SOURCE_STATES.iter().any(|state| state.as_str() == value)
                        ),
                        other => panic!("unexpected label {other}"),
                    }
                }
            }
            if line.starts_with("whalerein_hub_operations_total{") {
                operation_series += 1;
            }
        }
        assert_eq!(
            operation_series,
            OPERATION_KINDS.len() * OPERATION_OUTCOMES.len()
        );
    }

    #[test]
    fn counters_and_gauges_render() {
        let metrics = HubMetrics::new();
        metrics.set_cloud_state(CloudState::Ready);
        metrics.record_cloud_reconnect();
        metrics.record_cloud_reconnect();
        metrics.mark_cloud_ready(1_700_000_000_000);
        metrics.set_source_count(SourceState::Attached, 2);
        metrics.set_source_count(SourceState::Offline, 1);
        metrics.record_adapter_attach_failure();
        metrics.set_channels(3);
        metrics.set_watches(4);
        metrics.record_watch_replacement();
        metrics.record_error();
        metrics.set_recent_errors(7);
        metrics.record_operation(&OperationKind::Send, OperationOutcome::Confirmed);

        let text = metrics.render_prometheus();
        assert!(text.contains("whalerein_hub_cloud_state{state=\"ready\"} 1"));
        assert!(text.contains("whalerein_hub_cloud_reconnects_total 2"));
        assert!(text.contains("whalerein_hub_cloud_last_ready_timestamp_seconds 1700000000.000"));
        assert!(text.contains("whalerein_hub_sources_state{state=\"attached\"} 2"));
        assert!(text.contains("whalerein_hub_sources_state{state=\"offline\"} 1"));
        assert!(text.contains("whalerein_hub_adapter_attach_failures_total 1"));
        assert!(text.contains("whalerein_hub_channels 3"));
        assert!(text.contains("whalerein_hub_watches 4"));
        assert!(text.contains("whalerein_hub_watch_replacements_total 1"));
        assert!(text.contains("whalerein_hub_recent_errors 7"));
        assert!(text.contains("whalerein_hub_errors_total 1"));
        assert!(
            text.contains("whalerein_hub_operations_total{kind=\"send\",outcome=\"confirmed\"} 1")
        );
        assert!(metrics.uptime_seconds() >= 0.0);
    }
}
