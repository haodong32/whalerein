//! Hub metrics with a fixed label set.
//!
//! Every metric is an atomic counter or gauge. Label values come from closed
//! enums only: there is no device, session, source, path or trace label. That
//! keeps Prometheus cardinality bounded by the code, not by runtime data.

use std::fmt::Write as _;
use std::sync::atomic::{AtomicI64, AtomicU64, AtomicU8, Ordering};
use std::time::Instant;

use crate::runtime::{CloudState, RuntimeSnapshot, SourceState, HOST_SOURCE};
use crate::transport::alert_metrics::AlertMetrics;
use crate::transport::attachment_metrics::AttachmentMetrics;
use crate::types::{ExecutionOutcome, OperationKind};

/// Operation kinds exposed as the `kind` label. Any future or unknown kind is
/// folded into `other`.
pub const OPERATION_KINDS: [&str; 23] = [
    "list_instances",
    "list_sessions",
    "create_session",
    "read_history",
    "read_message_reply",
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
    "wait",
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
    /// Attachment counters owned by the transport router. Rendering reads them
    /// through this handle so `/metrics` has one surface, not two.
    attachment: std::sync::Mutex<Option<std::sync::Arc<AttachmentMetrics>>>,
    /// Host session-alert lane counters owned by the transport router.
    alert: std::sync::Mutex<Option<std::sync::Arc<AlertMetrics>>>,
    /// Serializes snapshot observation with rendering. A scrape must never
    /// interleave its gauge writes with another scrape's reads.
    scrape: std::sync::Mutex<()>,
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
            attachment: std::sync::Mutex::new(None),
            alert: std::sync::Mutex::new(None),
            scrape: std::sync::Mutex::new(()),
        }
    }

    pub fn uptime_seconds(&self) -> f64 {
        self.started_at.elapsed().as_secs_f64()
    }

    /// Install the transport-owned attachment counters rendered by `/metrics`.
    pub fn set_attachment_metrics(&self, metrics: std::sync::Arc<AttachmentMetrics>) {
        *self
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(metrics);
    }

    /// Install the transport-owned session-alert counters rendered by
    /// `/metrics`.
    pub fn set_alert_metrics(&self, metrics: std::sync::Arc<AlertMetrics>) {
        *self
            .alert
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(metrics);
    }

    /// Refresh the state gauges from one canonical snapshot.
    ///
    /// `/metrics` calls this on every scrape, so gauge freshness does not
    /// depend on `/debug/state` having been read first. Counters are never
    /// touched here.
    pub fn observe_snapshot(&self, snapshot: &RuntimeSnapshot) {
        let _guard = self
            .scrape
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.observe_snapshot_locked(snapshot);
    }

    fn observe_snapshot_locked(&self, snapshot: &RuntimeSnapshot) {
        self.set_cloud_state(snapshot.cloud.state);
        self.set_channels(snapshot.open_channels() as u64);
        self.set_watches(snapshot.active_watches() as u64);
        self.set_recent_errors(snapshot.recent_errors.len() as u64);
        for state in SOURCE_STATES {
            self.set_source_count(
                state,
                snapshot
                    .sources
                    .iter()
                    // The Host pseudo-source carries transport-owned channels and
                    // watches, not an agent instance. Counting it would inflate
                    // the agent source gauge by one whenever a device is paired.
                    .filter(|source| source.product != HOST_SOURCE)
                    .filter(|source| source.state == state)
                    .count() as u64,
            );
        }
    }

    /// Observe one snapshot and render it while holding the scrape lock.
    ///
    /// `/metrics` must never render gauges that mix two scrapes. Serializing
    /// the observe+render pair keeps one response internally coherent even
    /// when scrapes overlap.
    pub fn scrape(&self, snapshot: &RuntimeSnapshot) -> String {
        let _guard = self
            .scrape
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.observe_snapshot_locked(snapshot);
        self.render_prometheus_locked()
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
        let _guard = self
            .scrape
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        self.render_prometheus_locked()
    }

    fn render_prometheus_locked(&self) -> String {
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

        if let Some(attachment) = self
            .attachment
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            text.push_str(&attachment.render());
        }

        if let Some(alert) = self
            .alert
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
        {
            text.push_str(&alert.render());
        }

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
        OperationKind::ReadMessageReply => 4,
        OperationKind::ReadState
        | OperationKind::ReadModel
        | OperationKind::ListComposerCommands => 5,
        OperationKind::Watch => 6,
        OperationKind::Send => 7,
        OperationKind::Interrupt => 8,
        OperationKind::Fork => 9,
        OperationKind::ListModels => 10,
        OperationKind::SetModel => 11,
        OperationKind::Approve => 12,
        OperationKind::AnswerQuestion => 13,
        OperationKind::QueueList => 14,
        OperationKind::QueueEdit => 15,
        OperationKind::QueueRemove => 16,
        OperationKind::QueuePromote => 17,
        OperationKind::AttachmentOpen => 18,
        OperationKind::AttachmentPull => 19,
        OperationKind::AttachmentClose => 20,
        OperationKind::Wait => 21,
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
                        "disposition" => assert!(
                            ["retained", "carried", "replayed", "dropped"].contains(&value),
                            "disposition {value}"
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

    #[test]
    fn unified_metrics_keep_the_documented_attachment_families() {
        use crate::transport::attachment_metrics::UploadFailureReason;

        let metrics = HubMetrics::new();
        let attachment = std::sync::Arc::new(AttachmentMetrics::default());
        attachment.cache_hit();
        attachment.cache_miss();
        attachment.verify_found();
        attachment.verify_missing();
        attachment.verify_error();
        attachment.reupload();
        attachment.upload_failure(UploadFailureReason::Transport);
        attachment.upload_failure(UploadFailureReason::Rejected);
        attachment.flight_started();
        attachment.ttl_evictions(2);
        metrics.set_attachment_metrics(attachment);

        let text = metrics.render_prometheus();
        for expected in [
            "whalerein_hub_attachment_cache_hits_total 1",
            "whalerein_hub_attachment_cache_misses_total 1",
            "whalerein_hub_attachment_verify_total{result=\"found\"} 1",
            "whalerein_hub_attachment_verify_total{result=\"missing\"} 1",
            "whalerein_hub_attachment_verify_total{result=\"error\"} 1",
            "whalerein_hub_attachment_reuploads_total 1",
            "whalerein_hub_attachment_upload_failures_total 2",
            "whalerein_hub_attachment_upload_failure_reasons_total{reason=\"transport\"} 1",
            "whalerein_hub_attachment_flights 1",
            "whalerein_hub_attachment_ttl_evictions_total 2",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }

    #[test]
    fn unified_metrics_keep_the_documented_session_alert_families() {
        let metrics = HubMetrics::new();
        let alerts = std::sync::Arc::new(AlertMetrics::default());
        alerts.record_retained();
        alerts.record_carried();
        alerts.record_replayed();
        alerts.record_dropped();
        alerts.record_target_refresh_failure();
        metrics.set_alert_metrics(alerts);

        let text = metrics.render_prometheus();
        for expected in [
            "whalerein_hub_session_alerts_total{disposition=\"retained\"} 1",
            "whalerein_hub_session_alerts_total{disposition=\"carried\"} 1",
            "whalerein_hub_session_alerts_total{disposition=\"replayed\"} 1",
            "whalerein_hub_session_alerts_total{disposition=\"dropped\"} 1",
            "whalerein_hub_session_alert_target_refresh_failures_total 1",
        ] {
            assert!(text.contains(expected), "missing {expected} in {text}");
        }
    }

    #[test]
    fn observe_snapshot_refreshes_only_state_gauges() {
        use crate::runtime::{
            BuildInfo, ChannelState, ChannelSummary, CloudState, CloudStatus, RuntimeSnapshot,
            SourceState, SourceStatus, WatchState, WatchSummary,
        };

        let metrics = HubMetrics::new();
        metrics.record_cloud_reconnect();
        metrics.record_operation(&OperationKind::Send, OperationOutcome::Confirmed);
        let snapshot = RuntimeSnapshot::at(
            1_700_000_000_000,
            BuildInfo::current(),
            CloudStatus {
                state: CloudState::Ready,
                ..CloudStatus::default()
            },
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
                opened_unix_ms: 1,
                last_activity_unix_ms: None,
            }],
            vec![WatchSummary {
                id: "watch-1".to_string(),
                channel: "channel-1".to_string(),
                source: "host".to_string(),
                state: WatchState::Active,
                replacements: 0,
                started_unix_ms: 1,
            }],
            Vec::new(),
        );

        metrics.observe_snapshot(&snapshot);

        let text = metrics.render_prometheus();
        assert!(text.contains("whalerein_hub_cloud_state{state=\"ready\"} 1"));
        assert!(text.contains("whalerein_hub_channels 1"));
        assert!(text.contains("whalerein_hub_watches 1"));
        assert!(text.contains("whalerein_hub_sources_state{state=\"attached\"} 1"));
        // Counters are not derived from a snapshot sample.
        assert!(text.contains("whalerein_hub_cloud_reconnects_total 1"));
        assert!(
            text.contains("whalerein_hub_operations_total{kind=\"send\",outcome=\"confirmed\"} 1")
        );
    }

    #[test]
    fn metrics_source_state_excludes_host_pseudo_source() {
        use crate::runtime::{
            BuildInfo, CloudStatus, RuntimeSnapshot, SourceState, SourceStatus, HOST_SOURCE,
        };

        let metrics = HubMetrics::new();
        let snapshot = RuntimeSnapshot::at(
            1_700_000_000_000,
            BuildInfo::current(),
            CloudStatus::default(),
            vec![
                // The Host-owned transport row is not an agent instance.
                SourceStatus {
                    agent_id: None,
                    profile: String::new(),
                    status: crate::Availability::Offline,
                    conflict: false,
                    sessions: 0,
                    clients: 0,
                    last_seen_unix_ms: 0,
                    product: HOST_SOURCE.to_string(),
                    label: "Host".to_string(),
                    state: SourceState::Attached,
                    channels: 2,
                    watches: 3,
                    last_attached_unix_ms: None,
                    last_error: None,
                },
                SourceStatus {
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
                },
            ],
            Vec::new(),
            Vec::new(),
            Vec::new(),
        );

        metrics.observe_snapshot(&snapshot);

        let text = metrics.render_prometheus();
        assert!(
            text.contains("whalerein_hub_sources_state{state=\"attached\"} 0"),
            "the Host pseudo-source must not count as an attached agent: {text}"
        );
        assert!(
            text.contains("whalerein_hub_sources_state{state=\"offline\"} 1"),
            "only the real agent source is counted: {text}"
        );
    }
}
