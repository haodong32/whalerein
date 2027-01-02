//! Background session-alert detection.
//!
//! The Host derives one desensitized activity phase per managed session and
//! publishes transition-only signals to Access. Detection must not depend on any
//! Device watch: this monitor opens its own Host-owned adapter watch per active
//! session and re-derives the phase from the adapter event stream plus periodic
//! approval/question inventory reads.
//!
//! Phase derivation matches the client Core exactly:
//! actionable approvals > answerable questions > running > failed > completed,
//! and an idle session emits nothing.
//!
//! `running` is emitted on a phase change, plus one low-frequency keepalive
//! while a turn keeps running (25 minutes, below the one-hour Live Activity
//! stale window) so a long turn does not stop refreshing the device card.
//! Entering `running` again within 15 seconds of the last `running` emission is
//! coalesced, except a withdrawal after an attention phase, which is always
//! sent; the keepalive refreshes the same emission clock and is best effort
//! (never retained for replay). Attention and terminal transitions are sent
//! immediately, including the transition that withdraws an alert after a
//! desktop user resolves the pending approval or question. Because approvals
//! and questions also end by their own TTL without a native event, the detector
//! keeps refreshing the pending inventory while attention is pending (and after a
//! failed inventory read), so an expiry or a recovered read still advances the
//! derived phase. The refresh runs on the monitor tick (`DEFAULT_TICK`, 1 s):
//! each tick reads the O(1) unscoped approval and question inventories, and a
//! failed read is retried on the next tick without backoff. Batch-capable
//! adapters need an extra normalized `question_batches(session)` read per
//! pending session to know answerable-batch counts; those normalized counts are
//! cached and refreshed only for a session whose attention changed, whose flat
//! inventory shape/expiry crossed, or on a full baseline/`AttentionChangedAll`
//! re-read, so a steady pending card does not issue per-session RPCs every tick.
//! That promptness is deliberate
//! (expiry and recovery are otherwise invisible), but the steady-state adapter
//! cost is a product/ops trade-off; a slower pending cadence or bounded backoff
//! can be layered on without changing the transition semantics.
//!
//! The watch-opening inventory is the phase baseline, so it is retried on the
//! same tick until it succeeds: a failed baseline must not leave the tracker
//! permanently believing an active session is idle. Once readable, the baseline
//! is installed silently (state that existed at attach is not a transition)
//! unless a transition was already observed while it was missing.
//! A `Gap` re-baseline is retried the same way: a source that skips events and
//! then fails the recovered inventory read must not leave the tracker on the
//! pre-gap run phase.
//!
//! A transition observed while the transport is connected is never dropped just
//! because the bounded outbox is full: the monitor retains the signal (bounded)
//! and publishes it on the replacement connection the overflow requested. While
//! a retained signal is waiting, later transitions for any session queue behind
//! it so per-session order is preserved. A signal generated while no outbox is
//! installed happened during a transport gap and is still not replayed; the
//! replacement connection re-baselines silently.

use std::collections::{BTreeMap, BTreeSet, HashMap, VecDeque};
use std::sync::{Arc, Mutex, Weak};
use std::time::Duration;

use sha2::{Digest, Sha256};
use tokio::sync::{mpsc, watch};
use tokio::task::JoinHandle;
// Clock-aware Instant: identical to `std::time::Instant` under the real runtime,
// and advances with tokio's paused test clock so throttle/heartbeat/retry
// windows can be tested deterministically without wall-clock sleeps.
use tokio::time::Instant;

use whalerein_proto::SessionAlertSignal;

use crate::adapter::{AdapterError, AttachedInstance};
use crate::observe::logging::{self, LogFields};
use crate::observe::metrics::HubMetrics;
use crate::observe::Diagnostics;
use crate::router::{AlertTarget, Hub};
use crate::runtime::ErrorLayer;
use crate::transport::alert_metrics::AlertMetrics;
use crate::types::{ActivityEvent, Interests, LiveUpdate, NativeSessionId, SourceEvent};
use crate::util::now_unix_ms;

use super::{relay_version, Outbox};

/// Domain separator of the deterministic routing key. It must stay
/// byte-identical to the client Core derivation.
pub(crate) const ROUTE_KEY_DOMAIN: &str = "whalerein/push-route/v1";
/// Domain separator of the deterministic alert transition id.
pub(crate) const ALERT_EVENT_DOMAIN: &str = "whalerein/push-event/v1";
/// Length of every truncated SHA-256 hex key/id this module emits.
pub(crate) const TRUNCATED_HEX_LEN: usize = 32;
/// Coalescing window of the `running` phase, per session.
pub(crate) const RUNNING_THROTTLE: Duration = Duration::from_secs(15);
/// Low-frequency keepalive of the `running` phase, per session.
///
/// A continuous turn never changes phase again, so without a keepalive the
/// announced `running` phase would age out of the device Live Activity stale
/// window (one hour). The interval stays below that window, travels on the
/// existing monitor tick, and issues no adapter RPC.
pub(crate) const RUNNING_HEARTBEAT_INTERVAL: Duration = Duration::from_secs(25 * 60);
/// How often the monitor reconciles its watch set with the live session set and
/// each watch refreshes time-bounded attention inventory.
pub(crate) const DEFAULT_TICK: Duration = Duration::from_secs(1);
/// Bound on one adapter inventory read inside the detector.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);
/// Maximum reuse of a cached normalized zero count before one bounded
/// revalidation read. Admission-only answerability flips (for example DSH
/// `reply_queued` becoming answerable again when a queued reply is dropped
/// without settling and without a new event) leave the flat guard/version/items
/// unchanged, so a zero cached from an event or baseline must expire. Positive
/// counts are invalidated by attention events, guard/shape changes and expiry
/// and are not polled on this timer.
#[cfg(not(test))]
const ZERO_COUNT_REVALIDATE_INTERVAL: Duration = Duration::from_secs(15);
#[cfg(test)]
const ZERO_COUNT_REVALIDATE_INTERVAL: Duration = Duration::from_secs(1);
/// Bound on transitions retained while the connected outbox cannot accept them.
///
/// The buffer only holds signals refused by a full or closing outbox until the
/// overflow reconnect installs a replacement connection, so it normally drains
/// within one tick. The bound keeps memory fixed if the transport never
/// recovers; when it is reached the oldest transition is dropped and a bounded
/// warning is logged.
const PENDING_ALERT_LIMIT: usize = 64;

/// Transitions observed while connected that the transport outbox refused.
///
/// The router keeps a clone of the handle so graceful shutdown can close and
/// drain the monitor-owned buffer even though it is owned by the monitor task.
#[derive(Clone, Default)]
pub(super) struct PendingAlerts {
    queue: Arc<Mutex<PendingQueue>>,
    metrics: Option<Arc<AlertMetrics>>,
}

/// Retained transitions plus the graceful-shutdown gate.
///
/// Both the queue and the closed flag share one mutex so taking the retained
/// alerts for shutdown cannot race a watch task that is enqueueing one. The
/// monitor's flush also holds this guard across "remove from queue → enqueue on
/// outbox", which is what keeps per-session order: a newer transition can never
/// observe an empty queue while the last retained signal is still in flight to
/// the outbox. The guarded section only performs a non-blocking `try_send`, so
/// it cannot deadlock shutdown, reconnect or unrelated sessions.
#[derive(Default)]
struct PendingQueue {
    signals: VecDeque<SessionAlertSignal>,
    closed: bool,
}

impl PendingAlerts {
    fn with_metrics(metrics: Arc<AlertMetrics>) -> Self {
        Self {
            queue: Arc::new(Mutex::new(PendingQueue::default())),
            metrics: Some(metrics),
        }
    }

    fn lock_queue(&self) -> std::sync::MutexGuard<'_, PendingQueue> {
        self.queue
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Append one retained transition, evicting the oldest at the bound.
    fn push_locked(&self, queue: &mut PendingQueue, signal: SessionAlertSignal) {
        if queue.signals.len() >= PENDING_ALERT_LIMIT {
            queue.signals.pop_front();
            logging::warn(
                LogFields::new("session_alert", "pending_overflow")
                    .with_error_code("session_alert_pending_overflow"),
                "the undelivered session-alert buffer is full; dropped the oldest transition",
            );
            if let Some(metrics) = &self.metrics {
                metrics.record_dropped();
            }
        }
        queue.signals.push_back(signal);
        if let Some(metrics) = &self.metrics {
            metrics.record_retained();
        }
    }

    #[cfg(test)]
    fn is_empty(&self) -> bool {
        self.lock_queue().signals.is_empty()
    }

    #[cfg(test)]
    fn len(&self) -> usize {
        self.lock_queue().signals.len()
    }

    #[cfg(test)]
    fn push(&self, signal: SessionAlertSignal) {
        let mut queue = self.lock_queue();
        self.push_locked(&mut queue, signal);
    }

    #[cfg(test)]
    fn pop_front(&self) -> Option<SessionAlertSignal> {
        self.lock_queue().signals.pop_front()
    }

    fn record_dropped(&self) {
        if let Some(metrics) = &self.metrics {
            metrics.record_dropped();
        }
    }

    fn record_replayed(&self) {
        if let Some(metrics) = &self.metrics {
            metrics.record_replayed();
        }
    }

    #[cfg(test)]
    fn push_front(&self, signal: SessionAlertSignal) {
        self.lock_queue().signals.push_front(signal);
    }

    /// Hand one observed transition to the outbox behind any retained signals.
    ///
    /// While anything is retained, the new transition queues behind it so
    /// per-session order holds. Otherwise it is enqueued directly; the queue
    /// guard stays held across the emptiness check and the non-blocking send so
    /// a concurrent flush cannot overtake it after removing the last retained
    /// signal. The same guard makes a graceful-shutdown close authoritative: a
    /// transition observed after the drain is counted as dropped instead of
    /// entering an outbox that has no reader left.
    fn deliver_or_retain(&self, outbox: &Outbox, signal: SessionAlertSignal) {
        let mut queue = self.lock_queue();
        if queue.closed {
            drop(queue);
            self.record_dropped();
            return;
        }
        if !queue.signals.is_empty() {
            self.push_locked(&mut queue, signal);
            return;
        }
        let retry = signal.clone();
        if outbox
            .send(super::Outbound::SessionAlert { signal })
            .is_err()
        {
            self.push_locked(&mut queue, retry);
        }
    }

    /// Hand one best-effort keepalive to the outbox without ever retaining it.
    ///
    /// A keepalive is only useful while it is fresh, so it is dropped when the
    /// queue is closed, when a real transition is still retained ahead of it, or
    /// when the outbox refuses it. It never enters the retention queue: retaining
    /// it would push an approval or terminal transition out of the bounded buffer
    /// and replay a stale heartbeat after the reconnect.
    fn deliver_best_effort(&self, outbox: &Outbox, signal: SessionAlertSignal) {
        let queue = self.lock_queue();
        if queue.closed || !queue.signals.is_empty() {
            return;
        }
        let _ = outbox.send(super::Outbound::SessionAlert { signal });
    }

    /// Close the queue and drain every retained transition for graceful
    /// shutdown. Returns how many alerts were discarded; the caller records the
    /// single bounded shutdown disposition. Once closed, later observations are
    /// counted as dropped rather than silently retained.
    fn close_and_take_all(&self) -> usize {
        let mut queue = self.lock_queue();
        queue.closed = true;
        let count = queue.signals.len();
        queue.signals.clear();
        count
    }
}

/// Deterministic opaque routing key for one Host fingerprint and session.
pub(crate) fn session_route_key(host_fingerprint: &str, session_id: &str) -> String {
    let material = format!("{ROUTE_KEY_DOMAIN}\n{host_fingerprint}\n{session_id}");
    truncated_sha256_hex(&material)
}

/// Deterministic identity of one alert transition.
///
/// The per-session sequence disambiguates two transitions that happen at the
/// same clock tick with the same phase, so the id is unique per transition and
/// stable across retries of the same signal.
pub(crate) fn alert_event_id(
    route_key: &str,
    phase: AlertPhase,
    occurred_at_unix_ms: i64,
    sequence: u64,
) -> String {
    let material = format!(
        "{ALERT_EVENT_DOMAIN}\n{route_key}\n{}\n{occurred_at_unix_ms}\n{sequence}",
        phase.as_str()
    );
    truncated_sha256_hex(&material)
}

fn truncated_sha256_hex(material: &str) -> String {
    let digest = Sha256::digest(material.as_bytes());
    let mut encoded = String::with_capacity(TRUNCATED_HEX_LEN);
    for byte in digest.iter().take(TRUNCATED_HEX_LEN / 2) {
        encoded.push(char::from_digit(u32::from(byte >> 4), 16).expect("hex digit"));
        encoded.push(char::from_digit(u32::from(byte & 0x0f), 16).expect("hex digit"));
    }
    encoded
}

/// One desensitized activity phase. The wire enum values are fixed by
/// `proto/v1/alert.proto`.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum AlertPhase {
    Running,
    AwaitingApproval,
    AwaitingQuestion,
    Completed,
    Failed,
}

impl AlertPhase {
    /// Snake_case name shared with the Cloud JSON contract.
    pub(crate) fn as_str(self) -> &'static str {
        match self {
            Self::Running => "running",
            Self::AwaitingApproval => "awaiting_approval",
            Self::AwaitingQuestion => "awaiting_question",
            Self::Completed => "completed",
            Self::Failed => "failed",
        }
    }

    /// Numeric `SessionAlertPhase` wire value.
    pub(crate) fn wire_value(self) -> i32 {
        match self {
            Self::Running => 1,
            Self::AwaitingApproval => 2,
            Self::AwaitingQuestion => 3,
            Self::Completed => 4,
            Self::Failed => 5,
        }
    }

    fn is_attention(self) -> bool {
        matches!(self, Self::AwaitingApproval | Self::AwaitingQuestion)
    }

    fn is_terminal(self) -> bool {
        matches!(self, Self::Completed | Self::Failed)
    }
}

/// One consistent inventory snapshot of a session's activity inputs.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct AlertInputs {
    pub(crate) approvals: u32,
    pub(crate) questions: u32,
    pub(crate) running: bool,
}

/// Per-session transition tracker.
///
/// The tracker only knows the derived phase; it raises one signal per phase
/// change and applies the running throttle. It is pure so it can be unit
/// tested with an injected clock.
pub(crate) struct SessionAlertTracker {
    route_key: String,
    throttle: Duration,
    heartbeat: Duration,
    approvals: u32,
    questions: u32,
    running: bool,
    /// Terminal phase of the last finished turn while the session is idle.
    last_terminal: Option<AlertPhase>,
    /// `LiveUpdate::Ended.committed` of the latest attempt, consumed by the
    /// matching run-phase end so a failed turn can be reported as failed.
    last_ended_committed: Option<bool>,
    /// Phase most recently derived (and therefore the transition baseline).
    phase: Option<AlertPhase>,
    last_running_emit: Option<Instant>,
    sequence: u64,
}

impl SessionAlertTracker {
    pub(crate) fn new(
        route_key: impl Into<String>,
        throttle: Duration,
        heartbeat: Duration,
    ) -> Self {
        Self {
            route_key: route_key.into(),
            throttle,
            heartbeat,
            approvals: 0,
            questions: 0,
            running: false,
            last_terminal: None,
            last_ended_committed: None,
            phase: None,
            last_running_emit: None,
            sequence: 0,
        }
    }

    #[cfg(test)]
    pub(crate) fn route_key(&self) -> &str {
        &self.route_key
    }

    pub(crate) fn phase(&self) -> Option<AlertPhase> {
        self.phase
    }

    /// Install the watch-opening inventory without raising an alert: a session
    /// already waiting for the user before the detector attached is not a new
    /// transition.
    pub(crate) fn baseline(&mut self, inputs: AlertInputs) {
        self.approvals = inputs.approvals;
        self.questions = inputs.questions;
        self.running = inputs.running;
        self.phase = self.derive();
    }

    /// Install the watch-opening inventory at `now` without raising an alert.
    ///
    /// A session that is already running when the detector attaches records the
    /// keepalive clock as well, so attaching never immediately emits a heartbeat
    /// for a turn that was already announced by the pre-attach baseline.
    pub(crate) fn baseline_at(&mut self, inputs: AlertInputs, now: Instant) {
        self.baseline(inputs);
        if self.phase == Some(AlertPhase::Running) {
            self.last_running_emit = Some(now);
        }
    }

    /// Replace the approval/question counts after an inventory refresh.
    pub(crate) fn set_counts(&mut self, approvals: u32, questions: u32) {
        self.approvals = approvals;
        self.questions = questions;
    }

    /// Whether a time-bounded pending item can still change the derived phase
    /// without a source event (an approval or question reaching its TTL).
    pub(crate) fn has_pending_attention(&self) -> bool {
        self.approvals > 0 || self.questions > 0
    }

    /// Record an authoritative run-phase transition and return whether the
    /// session was previously running.
    pub(crate) fn note_running(&mut self, running: bool) -> bool {
        let was_running = self.running;
        self.running = running;
        if running {
            self.last_ended_committed = None;
        }
        was_running
    }

    /// Record the attempt outcome for the current turn.
    pub(crate) fn note_live_ended(&mut self, committed: bool) {
        self.last_ended_committed = Some(committed);
    }

    /// Finish the current turn: a non-committed attempt is a failure, anything
    /// else completes.
    pub(crate) fn note_turn_ended(&mut self) {
        self.running = false;
        let terminal = if self.last_ended_committed == Some(false) {
            AlertPhase::Failed
        } else {
            AlertPhase::Completed
        };
        self.last_terminal = Some(terminal);
        self.last_ended_committed = None;
    }

    fn derive(&self) -> Option<AlertPhase> {
        if self.approvals > 0 {
            return Some(AlertPhase::AwaitingApproval);
        }
        if self.questions > 0 {
            return Some(AlertPhase::AwaitingQuestion);
        }
        if self.running {
            return Some(AlertPhase::Running);
        }
        self.last_terminal.filter(|phase| phase.is_terminal())
    }

    fn pending_count(&self, phase: AlertPhase) -> u32 {
        match phase {
            AlertPhase::AwaitingApproval => self.approvals,
            AlertPhase::AwaitingQuestion => self.questions,
            _ => 0,
        }
    }

    /// Derive the current phase and return the signal for one phase change.
    ///
    /// The state is always advanced even when the running throttle suppresses
    /// the signal, so a suppressed transition is never re-emitted by a later
    /// unrelated event.
    pub(crate) fn observe(&mut self, now: Instant, now_ms: i64) -> Option<SessionAlertSignal> {
        let derived = self.derive();
        let previous = self.phase;
        let Some(phase) = derived else {
            self.phase = None;
            return None;
        };
        if previous == Some(phase) {
            return None;
        }
        self.phase = Some(phase);
        if phase == AlertPhase::Running {
            // A withdrawal of a pending alert must reach the device now even
            // inside the coalescing window; only a fresh run heartbeat is
            // throttled.
            let withdrawal = previous.is_some_and(AlertPhase::is_attention);
            if !withdrawal
                && self
                    .last_running_emit
                    .is_some_and(|last| now.saturating_duration_since(last) < self.throttle)
            {
                return None;
            }
            self.last_running_emit = Some(now);
        }
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some(SessionAlertSignal {
            host_id: String::new(),
            route_key: self.route_key.clone(),
            event_id: alert_event_id(&self.route_key, phase, now_ms, sequence),
            phase: phase.wire_value(),
            pending_count: self.pending_count(phase),
            timestamp_unix_ms: now_ms,
            relay_version: relay_version(),
        })
    }

    /// Derive the low-frequency `running` keepalive that is due, if any.
    ///
    /// The keepalive only refreshes an already announced `running` phase: it is
    /// due when that phase is still running with no approval or question able to
    /// replace it, the configured interval is non-zero, and at least that
    /// interval has elapsed since the last `running` emission. A missing
    /// emission instant is due because [`Self::baseline_at`] records it whenever
    /// the opening snapshot is already running, so `None` only means no
    /// `running` phase has been announced yet. On emission the same clock
    /// `observe` uses is refreshed and the shared sequence advances, so the
    /// keepalive carries a fresh transition id without repeating the previous
    /// phase signal.
    pub(crate) fn heartbeat(&mut self, now: Instant, now_ms: i64) -> Option<SessionAlertSignal> {
        if self.phase != Some(AlertPhase::Running)
            || !self.running
            || self.heartbeat.is_zero()
            || self.has_pending_attention()
        {
            return None;
        }
        if self
            .last_running_emit
            .is_some_and(|last| now.saturating_duration_since(last) < self.heartbeat)
        {
            return None;
        }
        self.last_running_emit = Some(now);
        let sequence = self.sequence;
        self.sequence = self.sequence.wrapping_add(1);
        Some(SessionAlertSignal {
            host_id: String::new(),
            route_key: self.route_key.clone(),
            event_id: alert_event_id(&self.route_key, AlertPhase::Running, now_ms, sequence),
            phase: AlertPhase::Running.wire_value(),
            pending_count: 0,
            timestamp_unix_ms: now_ms,
            relay_version: relay_version(),
        })
    }
}

/// Configuration of the background monitor. Tests use shorter intervals.
#[derive(Clone, Debug)]
pub struct SessionAlertConfig {
    /// Reconciliation tick between the live session set and the watch set, and
    /// the cadence of pending-inventory refreshes while attention is pending.
    pub tick: Duration,
    /// Per-session `running` coalescing window.
    pub running_throttle: Duration,
    /// Per-session low-frequency keepalive of a continuously running turn.
    pub running_heartbeat: Duration,
    /// Bound on one adapter inventory read.
    pub query_timeout: Duration,
}

impl Default for SessionAlertConfig {
    fn default() -> Self {
        Self {
            tick: DEFAULT_TICK,
            running_throttle: RUNNING_THROTTLE,
            running_heartbeat: RUNNING_HEARTBEAT_INTERVAL,
            query_timeout: QUERY_TIMEOUT,
        }
    }
}

/// Bounded observability endpoints for the background monitor.
///
/// The monitor runs as its own task, so it carries handles to the process
/// diagnostics ring and metrics instead of the router: a failed eligible-session
/// read becomes a bounded log, a diagnostic record and a counter rather than an
/// empty target list with no trace.
#[derive(Clone)]
struct AlertReporting {
    metrics: Arc<AlertMetrics>,
    diagnostics: Option<Arc<Diagnostics>>,
    hub_metrics: Option<Arc<HubMetrics>>,
}

impl AlertReporting {
    fn target_refresh_failed(&self) {
        const MESSAGE: &str = "the session-alert monitor could not read the eligible session list; releasing watches until the next tick";
        self.metrics.record_target_refresh_failure();
        logging::warn(
            LogFields::new("session_alert", "targets_unavailable")
                .with_error_code("session_alert_targets_unavailable"),
            MESSAGE,
        );
        let Some(diagnostics) = &self.diagnostics else {
            return;
        };
        diagnostics.record_error(
            "session_alert_targets_unavailable",
            ErrorLayer::Runtime,
            None::<String>,
            MESSAGE,
        );
        if let Some(metrics) = &self.hub_metrics {
            metrics.record_error();
            metrics.set_recent_errors(diagnostics.len() as u64);
        }
    }
}

/// Start the background alert monitor for this router.
///
/// Detection is enabled by the Cloud relay composition, not by this module, so
/// a standalone Host never opens background adapter watches.
impl super::HostRouter {
    pub fn enable_session_alerts(&self) {
        self.enable_session_alerts_with(SessionAlertConfig::default());
    }

    /// Start the monitor with explicit timing bounds. Only the first call wins.
    pub fn enable_session_alerts_with(&self, config: SessionAlertConfig) {
        if self
            .session_alerts_started
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.session_alerts_started
                .store(false, std::sync::atomic::Ordering::SeqCst);
            return;
        };
        let hub = Arc::downgrade(&self.hub);
        let outbox = Arc::clone(&self.outbox);
        let shutdown = self.shutdown_tx.subscribe();
        let metrics = self.alert_metrics();
        let pending = PendingAlerts::with_metrics(Arc::clone(&metrics));
        let reporting = AlertReporting {
            metrics,
            diagnostics: self.diagnostics(),
            hub_metrics: self.hub_metrics(),
        };
        let host_id = self.host_id.clone();
        let fingerprint = self.fingerprint();
        // Publish the handle before the monitor starts so graceful shutdown can
        // always close and count the retained buffer, even if the monitor task
        // has already exited.
        *self
            .retained_session_alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pending.clone());
        runtime.spawn(async move {
            run_session_alert_monitor(AlertMonitorLoop {
                hub,
                outbox,
                pending,
                host_id,
                fingerprint,
                config,
                reporting,
                shutdown,
            })
            .await;
        });
    }

    /// Close the monitor-owned retained alert buffer and return how many
    /// alerts graceful shutdown discarded.
    ///
    /// The monitor keeps observing until its task ends, so closing the queue
    /// under its own lock is what makes the shutdown count authoritative: a
    /// transition flushed or observed before the close is either already in the
    /// outbox (counted there) or drained here, and one observed afterwards is
    /// counted as dropped by [`PendingAlerts::deliver_or_retain`] instead of
    /// being retained or sent to an outbox with no reader.
    pub(crate) fn discard_retained_session_alerts(&self) -> usize {
        let pending = self
            .retained_session_alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        pending.map_or(0, |pending| pending.close_and_take_all())
    }

    /// Test seam: install `count` retained alerts in the monitor-owned buffer,
    /// as the monitor would after the outbox refused them. Returns false when
    /// detection was never enabled on this router.
    #[cfg(test)]
    pub(crate) fn fixture_retain_session_alerts(&self, count: usize) -> bool {
        let pending = self
            .retained_session_alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(pending) = pending else {
            return false;
        };
        for phase in 0..count {
            pending.push(SessionAlertSignal {
                phase: i32::try_from(phase).unwrap_or(i32::MAX),
                ..Default::default()
            });
        }
        true
    }

    /// Test seam: how many transitions are still retained in the monitor-owned
    /// buffer.
    #[cfg(test)]
    pub(crate) fn retained_session_alert_count(&self) -> usize {
        self.retained_session_alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .as_ref()
            .map_or(0, PendingAlerts::len)
    }
}

/// Maximum session-inventory pages fetched for one O(1) instance baseline.
const MAX_BASELINE_PAGES: usize = 64;
/// Maximum retry backoff multiplier for a failing monitor task.
const MAX_RETRY_BACKOFF_MULTIPLIER: u32 = 16;

struct AbortOnDrop(JoinHandle<()>);

impl Drop for AbortOnDrop {
    fn drop(&mut self) {
        self.0.abort();
    }
}

#[derive(Clone)]
struct AlertMonitorContext {
    outbox: Arc<Mutex<Option<Outbox>>>,
    pending: PendingAlerts,
    host_id: String,
    fingerprint: String,
    config: SessionAlertConfig,
}

struct InstanceMonitor {
    sessions: watch::Sender<BTreeMap<String, AlertTarget>>,
    task: AbortOnDrop,
}

/// One router's monitor run loop.
///
/// Groups eligible sessions by live instance incarnation and spawns one
/// instance-level monitor task per Agent. Adapters implementing
/// [`crate::AgentConnection::watch_activity`] use a single O(1) connection-wide
/// activity stream and O(1) bulk baseline; adapters that report `Unsupported`
/// fall back to per-session watches with bounded retry backoff.
struct AlertMonitorLoop {
    hub: Weak<Hub>,
    outbox: Arc<Mutex<Option<Outbox>>>,
    pending: PendingAlerts,
    host_id: String,
    fingerprint: String,
    config: SessionAlertConfig,
    reporting: AlertReporting,
    shutdown: tokio::sync::watch::Receiver<bool>,
}

async fn run_session_alert_monitor(run: AlertMonitorLoop) {
    let AlertMonitorLoop {
        hub,
        outbox,
        pending,
        host_id,
        fingerprint,
        config,
        reporting,
        mut shutdown,
    } = run;
    let context = AlertMonitorContext {
        outbox,
        pending,
        host_id,
        fingerprint,
        config,
    };
    let mut instances: BTreeMap<String, InstanceMonitor> = BTreeMap::new();
    let mut ticker = tokio::time::interval(context.config.tick.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        let shutdown_requested = tokio::select! {
            _ = ticker.tick() => false,
            changed = shutdown.changed() => changed.is_err() || *shutdown.borrow(),
        };
        if shutdown_requested {
            break;
        }
        let Some(upgraded) = hub.upgrade() else {
            break;
        };
        let active_outbox = context
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        // Deliver transitions retained when the previous connection's outbox
        // refused them (full or closing) before opening any fresh watch, so the
        // reconnect does not lose an observed attention alert or withdrawal and
        // the retained transitions keep their order ahead of new ones.
        if let Some(active_outbox) = active_outbox.as_ref() {
            flush_pending_session_alerts(&context.pending, active_outbox);
        }
        // Without a connected Access transport there is nowhere to forward a
        // transition; keep the detector idle instead of watching every session.
        let connected = active_outbox.is_some();
        if !connected {
            instances.clear();
            continue;
        }
        let targets = match upgraded.alert_targets() {
            Ok(targets) => targets,
            Err(_) => {
                // Keep the existing release-then-reopen policy, but make the
                // read failure visible instead of aborting every watch silently.
                reporting.target_refresh_failed();
                Vec::new()
            }
        };
        let mut grouped: BTreeMap<String, BTreeMap<String, AlertTarget>> = BTreeMap::new();
        for target in targets {
            grouped
                .entry(target.instance_key())
                .or_default()
                .insert(target.session_native.clone(), target);
        }
        for (instance_key, session_map) in &grouped {
            if let Some(existing) = instances.get(instance_key) {
                if !existing.task.0.is_finished() {
                    if *existing.sessions.borrow() != *session_map {
                        existing.sessions.send_replace(session_map.clone());
                    }
                    continue;
                }
            }
            let Some(representative) = session_map.values().next().cloned() else {
                continue;
            };
            let (sessions_tx, sessions_rx) = watch::channel(session_map.clone());
            let task_hub = Arc::downgrade(&upgraded);
            let task_context = context.clone();
            let handle = tokio::spawn(async move {
                run_instance_alert_monitor(task_hub, task_context, representative, sessions_rx)
                    .await;
            });
            instances.insert(
                instance_key.clone(),
                InstanceMonitor {
                    sessions: sessions_tx,
                    task: AbortOnDrop(handle),
                },
            );
        }
        instances.retain(|key, _| grouped.contains_key(key));
    }
}

/// Monitor all eligible sessions on one live instance incarnation.
async fn run_instance_alert_monitor(
    hub: Weak<Hub>,
    context: AlertMonitorContext,
    representative: AlertTarget,
    sessions_rx: watch::Receiver<BTreeMap<String, AlertTarget>>,
) {
    let Some(upgraded) = hub.upgrade() else {
        return;
    };
    let Ok(attached) = upgraded.alert_attached(&representative) else {
        return;
    };
    match attached.connection.watch_activity().await {
        Ok(events) => {
            run_activity_stream_monitor(hub, attached, events, context, sessions_rx).await;
        }
        Err(AdapterError::Unsupported) => {
            run_per_session_fallback_monitor(hub, context, sessions_rx).await;
        }
        Err(_) => {
            // Back off briefly before returning so the outer tick cannot spin
            // on a failing connection.
            tokio::time::sleep(context.config.tick.max(Duration::from_millis(1))).await;
        }
    }
}

struct TrackedSession {
    public_id: String,
    tracker: SessionAlertTracker,
    refresh_due: bool,
    needs_baseline: bool,
    observed: bool,
}

/// O(1) connection-wide activity monitor for one live instance.
async fn run_activity_stream_monitor(
    hub: Weak<Hub>,
    attached: Arc<AttachedInstance>,
    mut events: mpsc::Receiver<ActivityEvent>,
    context: AlertMonitorContext,
    mut sessions_rx: watch::Receiver<BTreeMap<String, AlertTarget>>,
) {
    let AlertMonitorContext {
        outbox,
        pending,
        host_id,
        fingerprint,
        config,
    } = context;
    let mut tracked: BTreeMap<String, TrackedSession> = BTreeMap::new();
    let initial_targets = sessions_rx.borrow_and_update().clone();
    for (native_id, target) in initial_targets {
        tracked.insert(
            native_id,
            TrackedSession {
                public_id: target.session_public.clone(),
                tracker: SessionAlertTracker::new(
                    session_route_key(&fingerprint, &target.session_public),
                    config.running_throttle,
                    config.running_heartbeat,
                ),
                refresh_due: false,
                needs_baseline: false,
                observed: false,
            },
        );
    }

    let mut baseline_installed = false;
    let base_tick = config.tick.max(Duration::from_millis(1));
    let mut baseline_retry_multiplier = 1u32;
    let mut next_baseline_retry = Instant::now();
    // Normalized answerable-question counts for batch-capable adapters. The
    // opening baseline primes it; ticks reuse it until an attention event or an
    // expiry crossing invalidates that session's entry.
    let mut question_batch_cache = QuestionBatchCache::default();
    if let Some(baseline) =
        read_instance_alert_baseline(&attached, config.query_timeout, &mut question_batch_cache)
            .await
    {
        let now = Instant::now();
        for (native_id, state) in &mut tracked {
            state
                .tracker
                .baseline_at(baseline.inputs_for(native_id), now);
        }
        baseline_installed = true;
    } else {
        next_baseline_retry = Instant::now() + base_tick;
        baseline_retry_multiplier = 2;
    }

    let mut refresh = tokio::time::interval(base_tick);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    let mut gap_rebaseline_due = false;

    loop {
        let mut signals = Vec::new();
        tokio::select! {
            changed = sessions_rx.changed() => {
                if changed.is_err() {
                    return;
                }
                let latest = sessions_rx.borrow_and_update().clone();
                tracked.retain(|native_id, _| latest.contains_key(native_id));
                let mut added = Vec::new();
                for (native_id, target) in latest {
                    if !tracked.contains_key(&native_id) {
                        tracked.insert(
                            native_id.clone(),
                            TrackedSession {
                                public_id: target.session_public.clone(),
                                tracker: SessionAlertTracker::new(
                                    session_route_key(&fingerprint, &target.session_public),
                                    config.running_throttle,
                                    config.running_heartbeat,
                                ),
                                refresh_due: false,
                                needs_baseline: false,
                                observed: false,
                            },
                        );
                        added.push(native_id);
                    }
                }
                if baseline_installed && !added.is_empty() {
                    if added.len() == 1 {
                        let native_id = &added[0];
                        let native = NativeSessionId(native_id.clone());
                        if let Some(inputs) =
                            read_alert_inputs(&attached, &native, config.query_timeout).await
                        {
                            question_batch_cache
                                .note_scoped_read(native_id, inputs.questions);
                            if let Some(state) = tracked.get_mut(native_id) {
                                state.tracker.baseline_at(inputs, Instant::now());
                            }
                        } else if let Some(state) = tracked.get_mut(native_id) {
                            state.needs_baseline = true;
                        }
                    } else if let Some(baseline) = read_instance_alert_baseline(
                        &attached,
                        config.query_timeout,
                        &mut question_batch_cache,
                    )
                    .await
                    {
                        let now = Instant::now();
                        for native_id in added {
                            if let Some(state) = tracked.get_mut(&native_id) {
                                state
                                    .tracker
                                    .baseline_at(baseline.inputs_for(&native_id), now);
                            }
                        }
                    } else {
                        for native_id in added {
                            if let Some(state) = tracked.get_mut(&native_id) {
                                state.needs_baseline = true;
                            }
                        }
                    }
                }
            }
            event = events.recv() => {
                let Some(event) = event else {
                    return;
                };
                let now = Instant::now();
                let now_ms = now_unix_ms();
                match event {
                    ActivityEvent::RunPhaseChanged { session, running } => {
                        if let Some(state) = tracked.get_mut(&session.0) {
                            let was_running = state.tracker.note_running(running);
                            if !running && was_running {
                                state.tracker.note_turn_ended();
                            }
                            if baseline_installed && !state.needs_baseline {
                                if let Some(hub) = hub.upgrade() {
                                    hub.record_session_activity(
                                        &state.public_id,
                                        running,
                                        (!running && was_running).then_some(now_ms),
                                    );
                                }
                            }
                            if let Some(signal) = state.tracker.observe(now, now_ms) {
                                signals.push(signal);
                            }
                            if (!baseline_installed || state.needs_baseline)
                                && state.tracker.phase().is_some()
                            {
                                state.observed = true;
                            }
                        }
                    }
                    ActivityEvent::TurnEnded { session, committed } => {
                        if let Some(state) = tracked.get_mut(&session.0) {
                            state.tracker.note_live_ended(committed);
                            let was_running = state.tracker.note_running(false);
                            if was_running {
                                state.tracker.note_turn_ended();
                            }
                            if baseline_installed && !state.needs_baseline {
                                if let Some(hub) = hub.upgrade() {
                                    hub.record_session_activity(
                                        &state.public_id,
                                        false,
                                        Some(now_ms),
                                    );
                                }
                            }
                            if let Some(signal) = state.tracker.observe(now, now_ms) {
                                signals.push(signal);
                            }
                            if (!baseline_installed || state.needs_baseline)
                                && state.tracker.phase().is_some()
                            {
                                state.observed = true;
                            }
                        }
                    }
                    ActivityEvent::AttentionChanged { session } => {
                        if tracked.contains_key(&session.0) {
                            match read_attention_counts(&attached, &session, config.query_timeout).await {
                                Some((approvals, questions)) => {
                                    question_batch_cache.note_scoped_read(&session.0, questions);
                                    if let Some(state) = tracked.get_mut(&session.0) {
                                        state.refresh_due = false;
                                        state.tracker.set_counts(approvals, questions);
                                        if baseline_installed && !state.needs_baseline {
                                            if let Some(hub) = hub.upgrade() {
                                                hub.set_session_needs_confirmation(
                                                    &state.public_id,
                                                    approvals > 0 || questions > 0,
                                                );
                                            }
                                        }
                                        if let Some(signal) = state.tracker.observe(now, now_ms) {
                                            signals.push(signal);
                                        }
                                        if (!baseline_installed || state.needs_baseline)
                                            && state.tracker.phase().is_some()
                                        {
                                            state.observed = true;
                                        }
                                    }
                                }
                                None => {
                                    question_batch_cache.invalidate(&session.0);
                                    if let Some(state) = tracked.get_mut(&session.0) {
                                        state.refresh_due = true;
                                    }
                                }
                            }
                        }
                    }
                    ActivityEvent::AttentionChangedAll => {
                        match read_instance_attention_maps(
                            &attached,
                            config.query_timeout,
                            &mut question_batch_cache,
                            true,
                        )
                        .await
                        {
                            Some((approvals_map, questions_map)) => {
                                for (native_id, state) in &mut tracked {
                                    let approvals = approvals_map.get(native_id).copied().unwrap_or(0);
                                    let questions = questions_map.get(native_id).copied().unwrap_or(0);
                                    state.refresh_due = false;
                                    state.tracker.set_counts(approvals, questions);
                                    if baseline_installed && !state.needs_baseline {
                                        if let Some(hub) = hub.upgrade() {
                                            hub.set_session_needs_confirmation(
                                                &state.public_id,
                                                approvals > 0 || questions > 0,
                                            );
                                        }
                                    }
                                    if let Some(signal) = state.tracker.observe(now, now_ms) {
                                        signals.push(signal);
                                    }
                                    if (!baseline_installed || state.needs_baseline)
                                        && state.tracker.phase().is_some()
                                    {
                                        state.observed = true;
                                    }
                                }
                            }
                            None => {
                                question_batch_cache.clear();
                                for state in tracked.values_mut() {
                                    // An idle instance may have entered this
                                    // refresh only because a cached normalized
                                    // zero reached its revalidation deadline.
                                    // Clearing the cache also drops that
                                    // deadline, so keep an explicit retry
                                    // obligation for every tracked session
                                    // instead of only the ones already known
                                    // to be pending. The next tick then reads
                                    // the authoritative unscoped inventory
                                    // once and clears the obligation.
                                    if !state.needs_baseline {
                                        state.refresh_due = true;
                                    }
                                }
                            }
                        }
                    }
                    ActivityEvent::SessionWithdrawn { session } => {
                        tracked.remove(&session.0);
                        question_batch_cache.invalidate(&session.0);
                    }
                    ActivityEvent::Gap { .. } => {
                        // A source gap may have hidden resolutions or new
                        // questions, so no cached normalized count survives it.
                        question_batch_cache.clear();
                        match read_instance_alert_baseline(
                            &attached,
                            config.query_timeout,
                            &mut question_batch_cache,
                        )
                        .await
                        {
                            Some(baseline) => {
                                let opening = !baseline_installed;
                                baseline_installed = true;
                                gap_rebaseline_due = false;
                                baseline_retry_multiplier = 1;
                                let now = Instant::now();
                                let now_ms = now_unix_ms();
                                for (native_id, state) in &mut tracked {
                                    let session_opening = opening || state.needs_baseline;
                                    state.needs_baseline = false;
                                    let inputs = baseline.inputs_for(native_id);
                                    if let Some(signal) = apply_recovered_inputs(
                                        &mut state.tracker,
                                        inputs,
                                        session_opening,
                                        state.observed,
                                        &mut state.refresh_due,
                                        now,
                                        now_ms,
                                    ) {
                                        signals.push(signal);
                                    }
                                    if baseline_installed && !session_opening {
                                        if let Some(hub) = hub.upgrade() {
                                            hub.set_session_needs_confirmation(
                                                &state.public_id,
                                                inputs.approvals > 0 || inputs.questions > 0,
                                            );
                                        }
                                    }
                                }
                            }
                            None => {
                                gap_rebaseline_due = true;
                                next_baseline_retry =
                                    Instant::now() + base_tick.saturating_mul(baseline_retry_multiplier);
                                baseline_retry_multiplier = baseline_retry_multiplier
                                    .saturating_mul(2)
                                    .min(MAX_RETRY_BACKOFF_MULTIPLIER);
                            }
                        }
                    }
                }
            }
            _ = refresh.tick() => {
                if !baseline_installed || gap_rebaseline_due {
                    let now = Instant::now();
                    if now < next_baseline_retry {
                        continue;
                    }
                    let opening = !baseline_installed;
                    if let Some(baseline) = read_instance_alert_baseline(
                        &attached,
                        config.query_timeout,
                        &mut question_batch_cache,
                    )
                    .await
                    {
                        baseline_installed = true;
                        gap_rebaseline_due = false;
                        baseline_retry_multiplier = 1;
                        let now = Instant::now();
                        let now_ms = now_unix_ms();
                        for (native_id, state) in &mut tracked {
                            let session_opening = opening || state.needs_baseline;
                            state.needs_baseline = false;
                            let inputs = baseline.inputs_for(native_id);
                            if let Some(signal) = apply_recovered_inputs(
                                &mut state.tracker,
                                inputs,
                                session_opening,
                                state.observed,
                                &mut state.refresh_due,
                                now,
                                now_ms,
                            ) {
                                signals.push(signal);
                            }
                            if baseline_installed && !session_opening {
                                if let Some(hub) = hub.upgrade() {
                                    hub.set_session_needs_confirmation(
                                        &state.public_id,
                                        inputs.approvals > 0 || inputs.questions > 0,
                                    );
                                }
                            }
                        }
                    } else {
                        next_baseline_retry =
                            Instant::now() + base_tick.saturating_mul(baseline_retry_multiplier);
                        baseline_retry_multiplier = baseline_retry_multiplier
                            .saturating_mul(2)
                            .min(MAX_RETRY_BACKOFF_MULTIPLIER);
                    }
                } else {
                    let pending_baselines: Vec<String> = tracked
                        .iter()
                        .filter(|(_, state)| state.needs_baseline)
                        .map(|(native_id, _)| native_id.clone())
                        .collect();
                    for native_id in pending_baselines {
                        let native = NativeSessionId(native_id.clone());
                        if let Some(inputs) =
                            read_alert_inputs(&attached, &native, config.query_timeout).await
                        {
                            question_batch_cache.note_scoped_read(&native_id, inputs.questions);
                            let now = Instant::now();
                            let now_ms = now_unix_ms();
                            if let Some(state) = tracked.get_mut(&native_id) {
                                state.needs_baseline = false;
                                if let Some(signal) = apply_recovered_inputs(
                                    &mut state.tracker,
                                    inputs,
                                    true,
                                    state.observed,
                                    &mut state.refresh_due,
                                    now,
                                    now_ms,
                                ) {
                                    signals.push(signal);
                                }
                            }
                        }
                    }
                    let tick_now = Instant::now();
                    if tracked.values().any(|state| {
                        !state.needs_baseline
                            && (state.refresh_due || state.tracker.has_pending_attention())
                    }) || question_batch_cache.has_zero_revalidation_due(tick_now)
                    {
                        let now = tick_now;
                        let now_ms = now_unix_ms();
                        match read_instance_attention_maps(
                            &attached,
                            config.query_timeout,
                            &mut question_batch_cache,
                            false,
                        )
                        .await
                        {
                            Some((approvals_map, questions_map)) => {
                                for (native_id, state) in &mut tracked {
                                    if state.needs_baseline {
                                        continue;
                                    }
                                    let approvals =
                                        approvals_map.get(native_id).copied().unwrap_or(0);
                                    let questions =
                                        questions_map.get(native_id).copied().unwrap_or(0);
                                    // A session the tracker last saw as idle can
                                    // acquire attention without an event (for
                                    // example a normalized-only admission flip
                                    // restored by the bounded zero revalidation).
                                    // Apply any refreshed pending inventory, not
                                    // only sessions already known to be pending.
                                    if !state.refresh_due
                                        && !state.tracker.has_pending_attention()
                                        && approvals == 0
                                        && questions == 0
                                    {
                                        continue;
                                    }
                                    state.refresh_due = false;
                                    state.tracker.set_counts(approvals, questions);
                                    if baseline_installed && !state.needs_baseline {
                                        if let Some(hub) = hub.upgrade() {
                                            hub.set_session_needs_confirmation(
                                                &state.public_id,
                                                approvals > 0 || questions > 0,
                                            );
                                        }
                                    }
                                    if let Some(signal) = state.tracker.observe(now, now_ms) {
                                        signals.push(signal);
                                    }
                                }
                            }
                            None => {
                                question_batch_cache.clear();
                                for state in tracked.values_mut() {
                                    // This failed read may have been the only
                                    // reason the tick ran: a cached normalized
                                    // zero reaching its revalidation deadline,
                                    // or a retry of an earlier failed refresh.
                                    // The cache (and with it every zero
                                    // deadline) is now cleared, so remember
                                    // the unconfirmed inventory for every
                                    // tracked session. Otherwise a quiet
                                    // zero-only instance would fail the tick
                                    // gate forever and miss an admission-only
                                    // flip to answerable. The next tick retries
                                    // from the authoritative unscoped
                                    // inventory and clears each obligation.
                                    if !state.needs_baseline {
                                        state.refresh_due = true;
                                    }
                                }
                            }
                        }
                    }
                }
                // A continuously running turn never changes phase again, so the
                // announced `running` phase would stop refreshing until the turn
                // ends. The keepalive rides this same tick: it issues no adapter
                // RPC and is best effort, so it is dropped rather than retained
                // when the transport is gone or a real transition is waiting.
                let now = Instant::now();
                let now_ms = now_unix_ms();
                for state in tracked.values_mut() {
                    if let Some(signal) = state.tracker.heartbeat(now, now_ms) {
                        publish_session_heartbeat(&outbox, &pending, &host_id, signal);
                    }
                }
            }
        }
        for mut signal in signals {
            signal.host_id.clone_from(&host_id);
            publish_session_alert(&outbox, &pending, signal);
        }
    }
}

struct InstanceAlertBaseline {
    approvals: HashMap<String, u32>,
    questions: HashMap<String, u32>,
    running: HashMap<String, bool>,
}

impl InstanceAlertBaseline {
    fn inputs_for(&self, native_id: &str) -> AlertInputs {
        AlertInputs {
            approvals: self.approvals.get(native_id).copied().unwrap_or(0),
            questions: self.questions.get(native_id).copied().unwrap_or(0),
            running: self.running.get(native_id).copied().unwrap_or(false),
        }
    }
}

/// Cached normalized answerable-question counts for batch-capable adapters.
///
/// Normalizing admission needs one `question_batches(session)` read per pending
/// session, far more expensive than the O(1) unscoped inventories. The cache
/// keeps the count derived from the last unscoped snapshot together with the
/// flat-item shape it was derived from. Ticks reuse the count while that shape
/// is unchanged; a scoped `AttentionChanged` read replaces the count, and a
/// changed flat inventory (including an expiry crossing) forces a fresh
/// normalized read for that session only. A cached zero is additionally
/// revalidated once per bounded TTL because admission-only answerability can
/// change without altering the flat shape.
#[derive(Default)]
struct QuestionBatchCache {
    sessions: HashMap<String, CachedQuestionCount>,
    /// Sessions whose flat inventory currently has only expired items and for
    /// which the one-shot expiry retirement read was already issued. Cleared
    /// when the session becomes live again or disappears from the flat list.
    retire_checked: BTreeSet<String>,
}

#[derive(Clone, Copy, Debug, PartialEq, Eq)]
struct CachedQuestionCount {
    count: u32,
    /// Number of unexpired flat question items the normalized count was derived
    /// from. `None` when the count came from a scoped event read before the next
    /// unscoped inventory snapshot supplied its shape.
    flat_items: Option<usize>,
    /// Earliest positive expiry among those flat items; `None` when none is
    /// time-bounded.
    earliest_expiry_unix_ms: Option<i64>,
    /// Order-independent identity of the flat items' guards/versions. A changed
    /// guard means the source state changed (for example a batch became
    /// answerable), so the normalized count must be re-read even if no event
    /// was delivered.
    flat_fingerprint: Option<u64>,
    /// When a cached zero count must be revalidated even though its flat shape
    /// is unchanged. `None` for positive counts (event/guard/expiry driven).
    revalidate_at: Option<Instant>,
}

impl CachedQuestionCount {
    fn matches(&self, flat: &FlatQuestionShape) -> bool {
        self.flat_items == Some(flat.items)
            && self.earliest_expiry_unix_ms == flat.earliest_expiry_unix_ms
            && self.flat_fingerprint == Some(flat.fingerprint)
    }

    /// A cached normalized zero can hide an admission-only flip that leaves the
    /// flat shape byte-identical; after the bounded TTL it is re-read once.
    fn zero_revalidation_due(&self, now: Instant) -> bool {
        self.count == 0 && self.revalidate_at.is_some_and(|at| now >= at)
    }
}

impl QuestionBatchCache {
    fn clear(&mut self) {
        self.sessions.clear();
        self.retire_checked.clear();
    }

    fn invalidate(&mut self, native_id: &str) {
        self.sessions.remove(native_id);
        self.retire_checked.remove(native_id);
    }

    fn has_zero_revalidation_due(&self, now: Instant) -> bool {
        self.sessions
            .values()
            .any(|entry| entry.zero_revalidation_due(now))
    }

    /// Fold a scoped event-read count into the cache. A known session keeps its
    /// flat-item shape; a newly noticed session learns the shape on the next
    /// unscoped snapshot (one reconcile read, not a per-tick loop).
    fn note_scoped_read(&mut self, native_id: &str, count: u32) {
        self.retire_checked.remove(native_id);
        match self.sessions.get_mut(native_id) {
            Some(entry) => {
                entry.count = count;
                entry.revalidate_at =
                    (count == 0).then(|| Instant::now() + ZERO_COUNT_REVALIDATE_INTERVAL);
            }
            None if count > 0 => {
                self.sessions.insert(
                    native_id.to_owned(),
                    CachedQuestionCount {
                        count,
                        flat_items: None,
                        earliest_expiry_unix_ms: None,
                        flat_fingerprint: None,
                        revalidate_at: None,
                    },
                );
            }
            None => {}
        }
    }
}

/// Shape of one session's unexpired flat question items in an unscoped
/// inventory snapshot.
#[derive(Default)]
struct FlatQuestionShape {
    items: usize,
    earliest_expiry_unix_ms: Option<i64>,
    fingerprint: u64,
}

/// Read pending approval and question counts for every session on one instance
/// in O(1) adapter calls: the two unscoped inventory queries, plus normalized
/// `question_batches` reads only for pending sessions the cache cannot answer
/// (or all pending sessions when `refresh_normalized` is set).
async fn read_instance_attention_maps(
    attached: &Arc<AttachedInstance>,
    timeout: Duration,
    question_cache: &mut QuestionBatchCache,
    refresh_normalized: bool,
) -> Option<(HashMap<String, u32>, HashMap<String, u32>)> {
    let now = now_unix_ms();
    let approvals = tokio::time::timeout(timeout, attached.connection.approvals(None)).await;
    let approvals_map = match approvals {
        Ok(Ok(items)) => count_unexpired_by_session(
            items
                .into_iter()
                .map(|item| (item.session.0, item.expires_at_unix_ms)),
            now,
        ),
        Ok(Err(AdapterError::Unsupported)) => HashMap::new(),
        Ok(Err(_)) | Err(_) => return None,
    };
    let questions = tokio::time::timeout(timeout, attached.connection.questions(None)).await;
    let questions_map = match questions {
        Ok(Ok(items)) => {
            if attached.connection.supports_question_batches() {
                read_normalized_question_counts(
                    attached,
                    timeout,
                    items,
                    now,
                    question_cache,
                    refresh_normalized,
                )
                .await?
            } else {
                question_cache.clear();
                count_unexpired_by_session(
                    items
                        .into_iter()
                        .map(|item| (item.session.0, item.expires_at_unix_ms)),
                    now,
                )
            }
        }
        Ok(Err(AdapterError::Unsupported)) => {
            question_cache.clear();
            HashMap::new()
        }
        Ok(Err(_)) | Err(_) => return None,
    };
    Some((approvals_map, questions_map))
}

/// Turn the unscoped flat question inventory into normalized per-session
/// answerable-batch counts, reusing cached counts between attention events and
/// expiry crossings.
///
/// The flat inventory's unexpired shape (item count and earliest positive
/// expiry) is the invalidation key: while a session's shape matches the cache,
/// only a real attention event can change its normalized answerability, and
/// once the earliest expiry passes the shape changes so that session is
/// refreshed exactly once. A session whose flat inventory has only expired
/// items gets one bounded normalized read so adapters like Codex that retire
/// expired batches only in `question_batches` still prune them; that session is
/// then dropped from the cache and never polled again while it stays
/// expired-only. A failed normalized read clears the cache so the retry starts
/// from authoritative data instead of a half-updated mix.
async fn read_normalized_question_counts(
    attached: &Arc<AttachedInstance>,
    timeout: Duration,
    items: Vec<crate::QuestionRequest>,
    now: i64,
    cache: &mut QuestionBatchCache,
    refresh: bool,
) -> Option<HashMap<String, u32>> {
    let mut pending: BTreeMap<String, FlatQuestionShape> = BTreeMap::new();
    let mut expired_only: BTreeSet<String> = BTreeSet::new();
    for item in items {
        if item.expires_at_unix_ms != 0 && item.expires_at_unix_ms <= now {
            expired_only.insert(item.session.0);
            continue;
        }
        let fingerprint = flat_item_fingerprint(&item);
        let shape = pending.entry(item.session.0).or_default();
        shape.items = shape.items.saturating_add(1);
        shape.fingerprint = shape.fingerprint.wrapping_add(fingerprint);
        if item.expires_at_unix_ms > 0 {
            shape.earliest_expiry_unix_ms = Some(
                shape
                    .earliest_expiry_unix_ms
                    .map_or(item.expires_at_unix_ms, |earliest| {
                        earliest.min(item.expires_at_unix_ms)
                    }),
            );
        }
    }
    // A live item for the session supersedes its expired-only retirement state.
    for session_id in pending.keys() {
        expired_only.remove(session_id);
        cache.retire_checked.remove(session_id);
    }
    cache
        .sessions
        .retain(|session_id, _| pending.contains_key(session_id));
    cache
        .retire_checked
        .retain(|session_id| expired_only.contains(session_id));
    // Codex retires expired batches only inside `question_batches` (its flat
    // snapshot never sweeps them). Issue that read once for a session whose
    // only remaining flat items are expired so the adapter cannot accumulate
    // dead batches; remember it so an adapter that keeps advertising expired
    // flat items cannot turn this into a per-tick poll.
    for session_id in expired_only {
        if !cache.retire_checked.insert(session_id.clone()) {
            continue;
        }
        let native = NativeSessionId(session_id);
        let batches =
            tokio::time::timeout(timeout, attached.connection.question_batches(&native)).await;
        match batches {
            Ok(Ok(_)) | Ok(Err(AdapterError::Unsupported)) => {}
            Ok(Err(_)) | Err(_) => {
                cache.clear();
                return None;
            }
        }
    }
    let mut counts = HashMap::new();
    let checked_at = Instant::now();
    for (session_id, shape) in pending {
        let cached = cache.sessions.get(&session_id).copied();
        let (count, revalidate_at) = match cached {
            Some(entry)
                if !refresh
                    && entry.matches(&shape)
                    && !entry.zero_revalidation_due(checked_at) =>
            {
                // Preserve the original zero-revalidation deadline across
                // cache reuses; only a fresh normalized read restarts it.
                (entry.count, entry.revalidate_at)
            }
            _ => {
                let native = NativeSessionId(session_id.clone());
                let batches =
                    tokio::time::timeout(timeout, attached.connection.question_batches(&native))
                        .await;
                let count = match batches {
                    Ok(Ok(inventory)) => count_answerable_batches(&inventory.batches),
                    Ok(Err(AdapterError::Unsupported)) => 0,
                    Ok(Err(_)) | Err(_) => {
                        cache.sessions.clear();
                        return None;
                    }
                };
                let revalidate_at =
                    (count == 0).then(|| checked_at + ZERO_COUNT_REVALIDATE_INTERVAL);
                (count, revalidate_at)
            }
        };
        cache.sessions.insert(
            session_id.clone(),
            CachedQuestionCount {
                count,
                flat_items: Some(shape.items),
                earliest_expiry_unix_ms: shape.earliest_expiry_unix_ms,
                flat_fingerprint: Some(shape.fingerprint),
                revalidate_at,
            },
        );
        if count > 0 {
            counts.insert(session_id, count);
        }
    }
    Some(counts)
}

/// Deterministic FNV-1a over one flat question item's identity (id, guard and
/// version). Adding the per-item hashes keeps a session's shape independent of
/// adapter item order while still changing whenever a batch's guard/version
/// changes (for example when it becomes answerable or unanswerable).
fn flat_item_fingerprint(item: &crate::QuestionRequest) -> u64 {
    let mut hash: u64 = 0xcbf2_9ce4_8422_2325;
    for bytes in [
        item.native_id.as_bytes(),
        item.native_guard.as_bytes(),
        &item.version.to_le_bytes(),
    ] {
        for byte in bytes {
            hash ^= u64::from(*byte);
            hash = hash.wrapping_mul(0x0000_0100_0000_01b3);
        }
    }
    hash
}

/// Read an instance-wide baseline (approvals, questions, and running flags)
/// without issuing per-session RPCs. Approval/question counts come from the
/// unscoped inventories; batch-capable adapters normalize the pending sessions
/// and prime the monitor's normalized-count cache.
async fn read_instance_alert_baseline(
    attached: &Arc<AttachedInstance>,
    timeout: Duration,
    question_cache: &mut QuestionBatchCache,
) -> Option<InstanceAlertBaseline> {
    let (approvals, questions) =
        read_instance_attention_maps(attached, timeout, question_cache, true).await?;
    let list_timeout = if timeout >= QUERY_TIMEOUT {
        Duration::from_secs(5)
    } else {
        timeout
    };
    let mut running = HashMap::new();
    let mut cursor: Option<String> = None;
    for _ in 0..MAX_BASELINE_PAGES {
        let page = tokio::time::timeout(
            list_timeout,
            attached.connection.list_sessions(cursor.clone()),
        )
        .await
        .ok()?
        .ok()?;
        for summary in page.sessions {
            running.insert(summary.native_id.0, summary.running);
        }
        match page.next_cursor {
            Some(next) if cursor.as_ref() != Some(&next) => cursor = Some(next),
            _ => {
                return Some(InstanceAlertBaseline {
                    approvals,
                    questions,
                    running,
                })
            }
        }
    }
    Some(InstanceAlertBaseline {
        approvals,
        questions,
        running,
    })
}

fn count_unexpired_by_session(
    items: impl Iterator<Item = (String, i64)>,
    now: i64,
) -> HashMap<String, u32> {
    let mut counts: HashMap<String, u32> = HashMap::new();
    for (session, expires) in items {
        if expires == 0 || expires > now {
            let entry = counts.entry(session).or_insert(0);
            *entry = entry.saturating_add(1);
        }
    }
    counts
}

/// Bound on concurrent per-session fallback watches per instance.
///
/// Adapters that support [`crate::AgentConnection::watch_activity`] use a
/// single O(1) connection-wide stream and never hit this path. This cap
/// prevents a fallback adapter with hundreds of historical sessions from
/// overwhelming a single local server process with concurrent `watch()` calls.
const MAX_FALLBACK_WATCHES: usize = 16;

/// Fallback per-session monitor for adapters that do not implement
/// [`crate::AgentConnection::watch_activity`] (such as synthetic fixtures or
/// legacy DSH App Server builds). Applies exponential backoff per target when a
/// watch exits quickly so a rejecting source cannot trigger a tight retry loop.
async fn run_per_session_fallback_monitor(
    hub: Weak<Hub>,
    context: AlertMonitorContext,
    mut sessions_rx: watch::Receiver<BTreeMap<String, AlertTarget>>,
) {
    let AlertMonitorContext {
        outbox,
        pending,
        host_id,
        fingerprint,
        config,
    } = context;
    struct FallbackTask {
        handle: AbortOnDrop,
        started_at: Instant,
    }
    struct RetryState {
        next_allowed: Instant,
        multiplier: u32,
    }

    let base_tick = config.tick.max(Duration::from_millis(1));
    let mut tasks: BTreeMap<String, FallbackTask> = BTreeMap::new();
    let mut retries: BTreeMap<String, RetryState> = BTreeMap::new();
    let mut ticker = tokio::time::interval(base_tick);
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);

    loop {
        let targets = sessions_rx.borrow_and_update().clone();
        let now = Instant::now();
        let wanted: BTreeSet<String> = targets.values().map(AlertTarget::key).collect();
        tasks.retain(|key, _| wanted.contains(key));
        retries.retain(|key, _| wanted.contains(key));
        for target in targets.into_values() {
            let key = target.key();
            if let Some(existing) = tasks.get(&key) {
                if !existing.handle.0.is_finished() {
                    continue;
                }
                let lifetime = now.saturating_duration_since(existing.started_at);
                if lifetime < base_tick.saturating_mul(2) {
                    let retry = retries.entry(key.clone()).or_insert(RetryState {
                        next_allowed: now,
                        multiplier: 1,
                    });
                    retry.next_allowed = now + base_tick.saturating_mul(retry.multiplier);
                    retry.multiplier = retry
                        .multiplier
                        .saturating_mul(2)
                        .min(MAX_RETRY_BACKOFF_MULTIPLIER);
                } else {
                    retries.remove(&key);
                }
                tasks.remove(&key);
            }
            if tasks.len() >= MAX_FALLBACK_WATCHES {
                continue;
            }
            if retries
                .get(&key)
                .is_some_and(|retry| now < retry.next_allowed)
            {
                continue;
            }
            let task_hub = hub.clone();
            let task_outbox = Arc::clone(&outbox);
            let task_pending = pending.clone();
            let task_host_id = host_id.clone();
            let task_fingerprint = fingerprint.clone();
            let task_config = config.clone();
            let handle = tokio::spawn(async move {
                run_session_alert_watch(
                    task_hub,
                    task_outbox,
                    task_pending,
                    task_host_id,
                    task_fingerprint,
                    target,
                    task_config,
                )
                .await;
            });
            tasks.insert(
                key,
                FallbackTask {
                    handle: AbortOnDrop(handle),
                    started_at: now,
                },
            );
        }

        tokio::select! {
            changed = sessions_rx.changed() => {
                if changed.is_err() {
                    break;
                }
            }
            _ = ticker.tick() => {}
        }
    }
}

/// One Host-owned adapter watch for one session.
///
/// The task returns when the watch ends, the target is replaced, or the
/// authority/incarnation changes; the monitor re-opens a fresh watch on its next
/// tick while the session is still active.
async fn run_session_alert_watch(
    hub: Weak<Hub>,
    outbox: Arc<Mutex<Option<Outbox>>>,
    pending: PendingAlerts,
    host_id: String,
    fingerprint: String,
    target: AlertTarget,
    config: SessionAlertConfig,
) {
    let Some(upgraded) = hub.upgrade() else {
        return;
    };
    let Ok(attached) = upgraded.alert_attached(&target) else {
        return;
    };
    let native = NativeSessionId(target.session_native.clone());
    let Ok(stream) = attached
        .connection
        .watch(
            &native,
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
    else {
        return;
    };
    let mut tracker = SessionAlertTracker::new(
        session_route_key(&fingerprint, &target.session_public),
        config.running_throttle,
        config.running_heartbeat,
    );
    // Whether the watch-opening inventory baseline has been installed. A failed
    // initial read leaves the tracker at its fabricated idle phase until the
    // tick retry succeeds.
    let base_tick = config.tick.max(Duration::from_millis(1));
    let mut baseline_installed = false;
    let mut baseline_retry_multiplier = 1u32;
    let mut next_baseline_retry = Instant::now();
    if let Some(inputs) = read_alert_inputs(&attached, &native, config.query_timeout).await {
        tracker.baseline_at(inputs, Instant::now());
        baseline_installed = true;
    } else {
        next_baseline_retry = Instant::now() + base_tick;
        baseline_retry_multiplier = 2;
    }
    let mut events = stream.events;
    let mut refresh = tokio::time::interval(base_tick);
    refresh.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    // Set when an event-triggered inventory read failed and the transition it
    // carried is still unconfirmed. The next refresh retries the read.
    let mut refresh_due = false;
    // Set when a `Gap` re-baseline read failed. A source gap can hide
    // transitions, so the recovery is silent, but it must still happen: the
    // tracker otherwise keeps the pre-gap run phase until an unrelated event.
    let mut gap_rebaseline_due = false;
    // Set once any phase was derived from an event while the baseline was still
    // missing, so a late baseline recovery reconciles instead of silently
    // overwriting an already announced transition.
    let mut observed = false;
    loop {
        let signal = tokio::select! {
            event = events.recv() => {
                let Some(event) = event else {
                    return;
                };
                let now = Instant::now();
                let now_ms = now_unix_ms();
                match event {
                    SourceEvent::RunPhaseChanged { running, .. } => {
                        let was_running = tracker.note_running(running);
                        if !running && was_running {
                            tracker.note_turn_ended();
                        }
                        if baseline_installed {
                            if let Some(hub) = hub.upgrade() {
                                hub.record_session_activity(
                                    &target.session_public,
                                    running,
                                    (!running && was_running).then_some(now_ms),
                                );
                            }
                        }
                        tracker.observe(now, now_ms)
                    }
                    SourceEvent::Live {
                        update: LiveUpdate::Ended { committed, .. },
                        ..
                    } => {
                        tracker.note_live_ended(committed);
                        // An attempt settlement is not the native turn
                        // boundary: DSH can settle or retry a step and keep
                        // the turn running. Only RunPhaseChanged(false) may
                        // end the cached turn and advance its watermark.
                        None
                    }
                    SourceEvent::ApprovalRequested(_)
                    | SourceEvent::ApprovalResolved { .. }
                    | SourceEvent::QuestionRequested(_)
                    | SourceEvent::QuestionResolved { .. }
                    | SourceEvent::QuestionsChanged { .. } => {
                        match read_attention_counts(&attached, &native, config.query_timeout).await {
                            Some((approvals, questions)) => {
                                refresh_due = false;
                                tracker.set_counts(approvals, questions);
                                if baseline_installed {
                                    if let Some(hub) = hub.upgrade() {
                                        hub.set_session_needs_confirmation(
                                            &target.session_public,
                                            approvals > 0 || questions > 0,
                                        );
                                    }
                                }
                                tracker.observe(now, now_ms)
                            }
                            None => {
                                refresh_due = true;
                                None
                            }
                        }
                    }
                    SourceEvent::SessionWithdrawn { .. } => return,
                    SourceEvent::Gap { .. } => {
                        // A source gap can hide transitions. Re-baseline silently
                        // unless an attention alert is pending or an unconfirmed
                        // event read is still outstanding, in which case the
                        // recovered snapshot must advance through `observe()` so
                        // withdrawals and turn ends are still published.
                        match read_alert_inputs(&attached, &native, config.query_timeout).await {
                            Some(inputs) => {
                                let opening = !baseline_installed;
                                baseline_installed = true;
                                gap_rebaseline_due = false;
                                baseline_retry_multiplier = 1;
                                let signal = apply_recovered_inputs(
                                    &mut tracker,
                                    inputs,
                                    opening,
                                    observed,
                                    &mut refresh_due,
                                    Instant::now(),
                                    now_unix_ms(),
                                );
                                if baseline_installed && !opening {
                                    if let Some(hub) = hub.upgrade() {
                                        hub.set_session_needs_confirmation(
                                            &target.session_public,
                                            inputs.approvals > 0 || inputs.questions > 0,
                                        );
                                    }
                                }
                                signal
                            }
                            None => {
                                gap_rebaseline_due = true;
                                next_baseline_retry = Instant::now()
                                    + base_tick.saturating_mul(baseline_retry_multiplier);
                                baseline_retry_multiplier = baseline_retry_multiplier
                                    .saturating_mul(2)
                                    .min(MAX_RETRY_BACKOFF_MULTIPLIER);
                                None
                            }
                        }
                    }
                    _ => None,
                }
            }
            _ = refresh.tick() => {
                if !baseline_installed || gap_rebaseline_due {
                    // The opening read or a Gap re-baseline failed, so the
                    // tracker has no authoritative run-phase/attention state
                    // (it is not merely silent). Retry the full read with
                    // bounded exponential backoff so an overloaded adapter is
                    // not hammered every tick.
                    let now = Instant::now();
                    if now < next_baseline_retry {
                        continue;
                    }
                    let now_ms = now_unix_ms();
                    let opening = !baseline_installed;
                    match read_alert_inputs(&attached, &native, config.query_timeout).await {
                        Some(inputs) => {
                            baseline_installed = true;
                            gap_rebaseline_due = false;
                            baseline_retry_multiplier = 1;
                            let signal = apply_recovered_inputs(
                                &mut tracker,
                                inputs,
                                opening,
                                observed,
                                &mut refresh_due,
                                now,
                                now_ms,
                            );
                            if baseline_installed && !opening {
                                if let Some(hub) = hub.upgrade() {
                                    hub.set_session_needs_confirmation(
                                        &target.session_public,
                                        inputs.approvals > 0 || inputs.questions > 0,
                                    );
                                }
                            }
                            signal
                        }
                        None => {
                            next_baseline_retry = Instant::now()
                                + base_tick.saturating_mul(baseline_retry_multiplier);
                            baseline_retry_multiplier = baseline_retry_multiplier
                                .saturating_mul(2)
                                .min(MAX_RETRY_BACKOFF_MULTIPLIER);
                            None
                        }
                    }
                } else if !refresh_due && !tracker.has_pending_attention() {
                    // A continuously running turn never changes phase again, so
                    // the same tick carries its low-frequency keepalive. It is
                    // best effort and never retained: a refused keepalive is
                    // dropped instead of being replayed after a reconnect.
                    let now = Instant::now();
                    let now_ms = now_unix_ms();
                    if let Some(signal) = tracker.heartbeat(now, now_ms) {
                        publish_session_heartbeat(&outbox, &pending, &host_id, signal);
                    }
                    continue;
                } else {
                    // A failed event read left the phase unconfirmed, and
                    // pending attention can expire without any adapter event.
                    // Re-read the authoritative inventory in either case so a
                    // skipped or time-based transition is still observed and
                    // published.
                    let now = Instant::now();
                    let now_ms = now_unix_ms();
                    match read_attention_counts(&attached, &native, config.query_timeout).await {
                        Some((approvals, questions)) => {
                            refresh_due = false;
                            tracker.set_counts(approvals, questions);
                            if baseline_installed {
                                if let Some(hub) = hub.upgrade() {
                                    hub.set_session_needs_confirmation(
                                        &target.session_public,
                                        approvals > 0 || questions > 0,
                                    );
                                }
                            }
                            tracker.observe(now, now_ms)
                        }
                        None => {
                            refresh_due = true;
                            None
                        }
                    }
                }
            }
        };
        if !baseline_installed && tracker.phase().is_some() {
            observed = true;
        }
        if let Some(mut signal) = signal {
            signal.host_id.clone_from(&host_id);
            publish_session_alert(&outbox, &pending, signal);
        }
    }
}

/// Apply a recovered full inventory snapshot after a missing opening baseline
/// or a `SourceEvent::Gap` (both immediate and tick-retried).
///
/// Re-baselining is silent when no transition is awaiting confirmation or
/// withdrawal. When an attention alert is pending, an event-triggered read was
/// still unconfirmed, or an event was already observed before the opening
/// baseline arrived, the recovered snapshot advances through `observe()` and
/// records `note_turn_ended()` if a previously running turn ended.
fn apply_recovered_inputs(
    tracker: &mut SessionAlertTracker,
    inputs: AlertInputs,
    opening: bool,
    observed: bool,
    refresh_due: &mut bool,
    now: Instant,
    now_ms: i64,
) -> Option<SessionAlertSignal> {
    let should_observe = if opening {
        *refresh_due || observed
    } else {
        *refresh_due || tracker.has_pending_attention()
    };
    if should_observe {
        *refresh_due = false;
        let was_running = tracker.note_running(inputs.running);
        if was_running && !inputs.running {
            tracker.note_turn_ended();
        }
        tracker.set_counts(inputs.approvals, inputs.questions);
        tracker.observe(now, now_ms)
    } else {
        tracker.baseline_at(inputs, now);
        None
    }
}

/// Read pending approval and question counts independently of runtime state.
///
/// Only a source that reports the lane as unsupported contributes zero pending
/// items. Any other failure leaves the inventory unknown: treating it as zero
/// would fabricate a withdrawal (or a phase flip) that no user action caused,
/// and a later healthy read would then silently disagree with the published
/// phase. The caller skips the transition in that case, matching how
/// [`read_running`] already reports an unreadable run phase as `None`.
async fn read_attention_counts(
    attached: &Arc<AttachedInstance>,
    native: &NativeSessionId,
    timeout: Duration,
) -> Option<(u32, u32)> {
    let approvals =
        tokio::time::timeout(timeout, attached.connection.approvals(Some(native))).await;
    let approvals = match approvals {
        Ok(Ok(items)) => count_unexpired(items.iter().map(|item| item.expires_at_unix_ms)),
        Ok(Err(AdapterError::Unsupported)) => 0,
        Ok(Err(_)) => return None,
        Err(_) => return None,
    };
    let questions = if attached.connection.supports_question_batches() {
        let batches =
            tokio::time::timeout(timeout, attached.connection.question_batches(native)).await;
        match batches {
            Ok(Ok(inventory)) => count_answerable_batches(&inventory.batches),
            Ok(Err(AdapterError::Unsupported)) => 0,
            Ok(Err(_)) => return None,
            Err(_) => return None,
        }
    } else {
        let questions =
            tokio::time::timeout(timeout, attached.connection.questions(Some(native))).await;
        match questions {
            Ok(Ok(items)) => count_unexpired(items.iter().map(|item| item.expires_at_unix_ms)),
            Ok(Err(AdapterError::Unsupported)) => 0,
            Ok(Err(_)) => return None,
            Err(_) => return None,
        }
    };
    Some((approvals, questions))
}

fn count_answerable_batches(batches: &[crate::question::NativeQuestionBatch]) -> u32 {
    batches
        .iter()
        .filter(|batch| {
            batch.answerable
                && match batch.deferred_content {
                    Some(detail) => {
                        detail.minimum_wire_bytes <= crate::question::QUESTION_DETAIL_BYTES
                    }
                    None => crate::question::wire_question_items(&batch.questions).is_some(),
                }
        })
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Read one consistent activity-input snapshot from the adapter.
///
/// Approval and question inventory calls are independent and bounded; a source
/// that does not implement them contributes zero pending items instead of
/// failing the whole read. A failed read (as opposed to an unsupported one)
/// yields `None` so no baseline is installed from unknown counts.
async fn read_alert_inputs(
    attached: &Arc<AttachedInstance>,
    native: &NativeSessionId,
    timeout: Duration,
) -> Option<AlertInputs> {
    let (approvals, questions) = read_attention_counts(attached, native, timeout).await?;
    let running = read_running(attached, native, timeout).await?;
    Some(AlertInputs {
        approvals,
        questions,
        running,
    })
}

/// Whether the source reports an active turn. `read_wait_state` is the cheap
/// path; sources without it fall back to the normalized runtime phase.
async fn read_running(
    attached: &Arc<AttachedInstance>,
    native: &NativeSessionId,
    timeout: Duration,
) -> Option<bool> {
    if let Ok(Ok(state)) =
        tokio::time::timeout(timeout, attached.connection.read_wait_state(native)).await
    {
        return Some(state.running);
    }
    let state = tokio::time::timeout(timeout, attached.connection.read_state(native)).await;
    match state {
        Ok(Ok(state)) => Some(matches!(state.phase.as_str(), "running" | "active")),
        _ => None,
    }
}

fn count_unexpired(expiries: impl Iterator<Item = i64>) -> u32 {
    let now = now_unix_ms();
    expiries
        .filter(|expires| *expires == 0 || *expires > now)
        .count()
        .try_into()
        .unwrap_or(u32::MAX)
}

/// Hand one signal to the connected transport outbox.
///
/// A missing outbox means the Access transport is already disconnected: the
/// transition happened during a transport gap and is deliberately not replayed,
/// matching the silent re-baseline contract. When the outbox is present but
/// refuses the signal (full or closing), the transport recycles the connection;
/// the signal is retained so it is delivered on the replacement connection
/// instead of being lost to queue pressure. While an earlier signal is
/// retained, later transitions queue behind it so per-session order holds. The
/// control outbox never blocks the caller.
fn publish_session_alert(
    outbox: &Arc<Mutex<Option<Outbox>>>,
    pending: &PendingAlerts,
    signal: SessionAlertSignal,
) {
    let outbox = outbox
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(outbox) = outbox else {
        // A watch that observed a transition before the monitor noticed the
        // disconnect has no connected transport to carry it; the gap policy
        // still drops it, but the loss is counted instead of silent.
        pending.record_dropped();
        return;
    };
    pending.deliver_or_retain(&outbox, signal);
}

/// Hand the low-frequency `running` keepalive to the connected transport.
///
/// A keepalive loses its purpose once stale, so it is best effort: it is
/// dropped when no transport is connected, when a real transition is still
/// retained ahead of it, or when the outbox refuses it. Unlike
/// [`publish_session_alert`] it never enters the retention buffer and never
/// counts as a dropped transition. Like every other transition signal it is
/// stamped with the publishing Host identity, because Access validates
/// `signal.host_id` against the verified Host principal and would reject an
/// unstamped keepalive.
fn publish_session_heartbeat(
    outbox: &Arc<Mutex<Option<Outbox>>>,
    pending: &PendingAlerts,
    host_id: &str,
    mut signal: SessionAlertSignal,
) {
    signal.host_id = host_id.to_owned();
    let outbox = outbox
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    let Some(outbox) = outbox else {
        return;
    };
    pending.deliver_best_effort(&outbox, signal);
}

/// Deliver retained transitions to a replacement transport outbox in order.
///
/// A signal that still cannot be enqueued stays at the front of the buffer for
/// the next tick; [`Outbox::send`] has already requested another reconnect.
fn flush_pending_session_alerts(pending: &PendingAlerts, outbox: &Outbox) {
    flush_pending_alerts(pending, |outbound| outbox.send(outbound));
}

/// Flush retained transitions through an injectable, non-blocking enqueue.
///
/// Production passes `Outbox::send`; tests pass a gated closure to hold the
/// flush after one signal left the queue but before it was enqueued, so the
/// concurrent-publisher interleaving is deterministic instead of relying on
/// thread scheduling.
///
/// The pending queue stays locked from removing a signal until the enqueue
/// attempt finishes. That serializes the flush with [`publish_session_alert`],
/// so a newer transition cannot be sent directly while the last retained one is
/// between removal and enqueue. The lock only spans the non-blocking
/// `try_send`: control frames and unrelated sessions are never blocked on an
/// await, and shutdown/recycle cannot deadlock behind it.
fn flush_pending_alerts(
    pending: &PendingAlerts,
    mut send: impl FnMut(super::Outbound) -> Result<bool, ()>,
) {
    let mut queue = pending.lock_queue();
    if queue.closed {
        return;
    }
    while let Some(signal) = queue.signals.pop_front() {
        if send(super::Outbound::SessionAlert {
            signal: signal.clone(),
        })
        .is_err()
        {
            queue.signals.push_front(signal);
            break;
        }
        pending.record_replayed();
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::transport::router::{HostRouter, Outbound};

    fn inputs(approvals: u32, questions: u32, running: bool) -> AlertInputs {
        AlertInputs {
            approvals,
            questions,
            running,
        }
    }

    #[test]
    fn route_key_matches_the_client_core_derivation() {
        let tracker = SessionAlertTracker::new(
            "route-key-value",
            RUNNING_THROTTLE,
            RUNNING_HEARTBEAT_INTERVAL,
        );
        assert_eq!(tracker.route_key(), "route-key-value");
        let route = session_route_key("fingerprint-1", "session-1");
        assert_eq!(route.len(), 32);
        assert!(route
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(route, "103b8f7a2dc1b6c43884f9ae59161c78");
        assert_eq!(route, session_route_key("fingerprint-1", "session-1"));
        assert_ne!(route, session_route_key("fingerprint-2", "session-1"));
        assert_ne!(route, session_route_key("fingerprint-1", "session-2"));
    }

    #[test]
    fn alert_event_ids_are_unique_per_transition() {
        let route = session_route_key("fingerprint-1", "session-1");
        let first = alert_event_id(&route, AlertPhase::Running, 1_798_000_000_000, 0);
        assert_eq!(first.len(), 32);
        assert!(first
            .chars()
            .all(|c| c.is_ascii_hexdigit() && !c.is_ascii_uppercase()));
        assert_eq!(first, "ac9df90b7d11e77341c1e8a790979d7a");
        assert_eq!(
            first,
            alert_event_id(&route, AlertPhase::Running, 1_798_000_000_000, 0)
        );
        assert_ne!(
            first,
            alert_event_id(&route, AlertPhase::Running, 1_798_000_000_000, 1)
        );
        assert_ne!(
            first,
            alert_event_id(&route, AlertPhase::Completed, 1_798_000_000_000, 0)
        );
    }

    #[test]
    fn phase_priority_is_approvals_then_questions_then_running() {
        let now = Instant::now();
        let mut tracker =
            SessionAlertTracker::new("route", RUNNING_THROTTLE, RUNNING_HEARTBEAT_INTERVAL);
        tracker.baseline(inputs(0, 0, false));
        assert_eq!(tracker.phase(), None);

        tracker.note_running(true);
        let running = tracker.observe(now, 1).expect("running signal");
        assert_eq!(running.phase, AlertPhase::Running.wire_value());
        assert_eq!(running.pending_count, 0);

        tracker.set_counts(2, 0);
        let approval = tracker
            .observe(now + Duration::from_secs(1), 2)
            .expect("approval signal");
        assert_eq!(approval.phase, AlertPhase::AwaitingApproval.wire_value());
        assert_eq!(approval.pending_count, 2);

        tracker.set_counts(2, 1);
        assert!(
            tracker.observe(now + Duration::from_secs(2), 3).is_none(),
            "a count change inside one phase is not a new transition"
        );

        tracker.set_counts(0, 1);
        let question = tracker
            .observe(now + Duration::from_secs(3), 4)
            .expect("question signal");
        assert_eq!(question.phase, AlertPhase::AwaitingQuestion.wire_value());
        assert_eq!(question.pending_count, 1);

        tracker.set_counts(0, 0);
        let withdrawn = tracker
            .observe(now + Duration::from_secs(4), 5)
            .expect("withdrawal signal");
        assert_eq!(withdrawn.phase, AlertPhase::Running.wire_value());
    }

    #[test]
    fn desktop_resolution_withdraws_attention_inside_the_throttle_window() {
        let now = Instant::now();
        let mut tracker =
            SessionAlertTracker::new("route", RUNNING_THROTTLE, RUNNING_HEARTBEAT_INTERVAL);
        tracker.baseline(inputs(0, 0, false));
        tracker.note_running(true);
        assert!(tracker.observe(now, 1).is_some());
        tracker.set_counts(1, 0);
        assert_eq!(
            tracker
                .observe(now + Duration::from_millis(10), 2)
                .unwrap()
                .phase,
            AlertPhase::AwaitingApproval.wire_value()
        );
        // The user resolved the approval on the desktop one millisecond later.
        tracker.set_counts(0, 0);
        let signal = tracker
            .observe(now + Duration::from_millis(11), 3)
            .expect("a withdrawal must bypass the running throttle");
        assert_eq!(signal.phase, AlertPhase::Running.wire_value());
    }

    #[test]
    fn running_is_coalesced_to_one_signal_per_window() {
        let now = Instant::now();
        let mut tracker =
            SessionAlertTracker::new("route", Duration::from_secs(15), RUNNING_HEARTBEAT_INTERVAL);
        tracker.baseline(inputs(0, 0, false));
        tracker.note_running(true);
        assert!(tracker.observe(now, 1).is_some(), "first run heartbeat");
        tracker.note_running(false);
        tracker.note_turn_ended();
        let completed = tracker.observe(now, 2).expect("completed signal");
        assert_eq!(completed.phase, AlertPhase::Completed.wire_value());

        // A new turn starts immediately after the previous one. Its running
        // signal is inside the coalescing window, so it is dropped.
        tracker.note_running(true);
        assert!(tracker.observe(now + Duration::from_secs(1), 3).is_none());
        assert_eq!(tracker.phase(), Some(AlertPhase::Running));

        // Past the window a fresh running transition is published again.
        tracker.note_running(false);
        tracker.note_live_ended(false);
        tracker.note_turn_ended();
        assert_eq!(
            tracker
                .observe(now + Duration::from_secs(16), 4)
                .unwrap()
                .phase,
            AlertPhase::Failed.wire_value()
        );
        tracker.note_running(true);
        assert_eq!(
            tracker
                .observe(now + Duration::from_secs(17), 5)
                .unwrap()
                .phase,
            AlertPhase::Running.wire_value()
        );
    }

    #[test]
    fn running_heartbeat_is_not_due_before_the_configured_interval() {
        let now = Instant::now();
        let heartbeat = Duration::from_secs(300);
        let mut tracker = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        tracker.baseline_at(inputs(0, 0, true), now);
        assert_eq!(tracker.phase(), Some(AlertPhase::Running));
        assert!(
            tracker.heartbeat(now, 1).is_none(),
            "a baseline that is already running must not emit a keepalive immediately"
        );
        assert!(
            tracker
                .heartbeat(now + heartbeat - Duration::from_millis(1), 2)
                .is_none(),
            "the keepalive is not due before the configured interval elapses"
        );

        // A running transition observed after the baseline arms the same clock,
        // so its keepalive is not immediately due either.
        let mut transitioned = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        transitioned.baseline_at(inputs(0, 0, false), now);
        transitioned.note_running(true);
        assert!(transitioned.observe(now, 3).is_some());
        assert!(transitioned
            .heartbeat(now + Duration::from_millis(10), 4)
            .is_none());
    }

    #[test]
    fn running_heartbeat_repeats_with_a_fresh_event_id_and_sequence() {
        let now = Instant::now();
        let heartbeat = Duration::from_secs(300);
        let mut tracker = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        tracker.baseline_at(inputs(0, 0, true), now);
        let route_key = tracker.route_key().to_owned();

        let first = tracker
            .heartbeat(now + heartbeat, 1_798_000_000_000)
            .expect("the first keepalive is due after one interval");
        assert_eq!(first.phase, AlertPhase::Running.wire_value());
        assert_eq!(first.pending_count, 0);
        assert_eq!(first.timestamp_unix_ms, 1_798_000_000_000);
        assert_eq!(
            first.event_id,
            alert_event_id(&route_key, AlertPhase::Running, 1_798_000_000_000, 0),
            "a keepalive carries the same transition-id shape as observe"
        );

        let second = tracker
            .heartbeat(now + heartbeat + heartbeat, 1_798_000_060_000)
            .expect("the next keepalive is due after another interval");
        assert_ne!(
            first.event_id, second.event_id,
            "each keepalive must carry a fresh event id"
        );
        assert_eq!(
            second.event_id,
            alert_event_id(&route_key, AlertPhase::Running, 1_798_000_060_000, 1),
            "the keepalive advances the same per-session sequence as observe"
        );
        assert!(
            tracker
                .heartbeat(now + heartbeat + heartbeat + heartbeat, 1_798_000_120_000)
                .is_some(),
            "the interval keeps repeating while the turn keeps running"
        );
    }

    #[test]
    fn running_heartbeat_is_silent_outside_a_continuous_running_phase() {
        let now = Instant::now();
        let heartbeat = Duration::from_secs(300);

        // Idle: no phase has been announced, so there is nothing to refresh.
        let mut idle = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        idle.baseline_at(inputs(0, 0, false), now);
        assert!(idle.heartbeat(now + heartbeat, 1).is_none());

        // Pending attention wins over running, even before the phase is
        // re-derived: a keepalive must never compete with an alert.
        let mut attention = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        attention.baseline_at(inputs(0, 0, true), now);
        attention.set_counts(1, 0);
        assert!(attention.heartbeat(now + heartbeat, 2).is_none());
        assert_eq!(
            attention
                .observe(now + heartbeat, 2)
                .map(|signal| signal.phase),
            Some(AlertPhase::AwaitingApproval.wire_value())
        );
        assert!(attention
            .heartbeat(now + heartbeat + heartbeat, 3)
            .is_none());

        // Terminal: the turn ended, so its announced running phase is gone.
        let mut terminal = SessionAlertTracker::new("route", RUNNING_THROTTLE, heartbeat);
        terminal.baseline_at(inputs(0, 0, true), now);
        terminal.note_running(false);
        terminal.note_turn_ended();
        assert_eq!(
            terminal
                .observe(now + Duration::from_secs(1), 4)
                .map(|signal| signal.phase),
            Some(AlertPhase::Completed.wire_value())
        );
        assert!(terminal.heartbeat(now + heartbeat + heartbeat, 5).is_none());

        // A zero interval disables the keepalive entirely.
        let mut disabled = SessionAlertTracker::new("route", RUNNING_THROTTLE, Duration::ZERO);
        disabled.baseline_at(inputs(0, 0, true), now);
        assert!(disabled.heartbeat(now + heartbeat, 6).is_none());
    }

    #[test]
    fn terminal_outcome_tracks_the_attempt_commit() {
        let now = Instant::now();
        let mut tracker =
            SessionAlertTracker::new("route", RUNNING_THROTTLE, RUNNING_HEARTBEAT_INTERVAL);
        tracker.baseline(inputs(0, 0, false));

        tracker.note_running(true);
        tracker.observe(now, 1);
        tracker.note_live_ended(false);
        tracker.note_running(false);
        tracker.note_turn_ended();
        let failed = tracker.observe(now, 2).expect("failed signal");
        assert_eq!(failed.phase, AlertPhase::Failed.wire_value());

        tracker.note_running(true);
        tracker.observe(now, 3);
        tracker.note_live_ended(true);
        tracker.note_running(false);
        tracker.note_turn_ended();
        let completed = tracker.observe(now, 4).expect("completed signal");
        assert_eq!(completed.phase, AlertPhase::Completed.wire_value());
    }

    #[test]
    fn expiry_zero_counts_as_unexpired() {
        assert_eq!(count_unexpired([0, now_unix_ms() + 60_000].into_iter()), 2);
        assert_eq!(count_unexpired([now_unix_ms() - 60_000].into_iter()), 0);
    }

    #[test]
    fn pending_alerts_keep_order_and_drop_the_oldest_when_full() {
        let pending = PendingAlerts::default();
        let probe = |phase: i32| SessionAlertSignal {
            phase,
            ..Default::default()
        };
        assert!(pending.is_empty());
        for phase in 0..=(PENDING_ALERT_LIMIT as i32 + 1) {
            pending.push(probe(phase));
        }
        assert!(!pending.is_empty());

        let mut phases = Vec::new();
        while let Some(signal) = pending.pop_front() {
            phases.push(signal.phase);
        }
        // The two oldest transitions were evicted; the newest stay in order.
        assert_eq!(phases.len(), PENDING_ALERT_LIMIT);
        assert_eq!(phases[0], 2);
        assert_eq!(phases[phases.len() - 1], PENDING_ALERT_LIMIT as i32 + 1);

        // A failed flush restores the signal at the head so order is preserved.
        pending.push(probe(7));
        pending.push_front(probe(3));
        assert_eq!(pending.pop_front().expect("restored head").phase, 3);
        assert_eq!(pending.pop_front().expect("queued tail").phase, 7);
        assert!(pending.is_empty());
    }

    #[test]
    fn pending_alert_metrics_count_each_retention_and_eviction() {
        let metrics = Arc::new(AlertMetrics::default());
        let pending = PendingAlerts::with_metrics(Arc::clone(&metrics));
        for phase in 0..(PENDING_ALERT_LIMIT as i32 + 2) {
            pending.push(SessionAlertSignal {
                phase,
                ..Default::default()
            });
        }
        assert_eq!(
            metrics.retained_total(),
            PENDING_ALERT_LIMIT as u64 + 2,
            "every refused transition admitted to the pending buffer is counted"
        );
        assert_eq!(
            metrics.dropped_total(),
            2,
            "each eviction of the oldest pending transition is counted"
        );
        assert_eq!(metrics.carried_total(), 0);
        assert_eq!(metrics.replayed_total(), 0);
        assert_eq!(
            metrics.retained_total() - metrics.dropped_total(),
            PENDING_ALERT_LIMIT as u64,
            "the remaining retained signals match the bounded buffer"
        );
    }

    #[test]
    fn a_transition_observed_without_an_outbox_is_counted_as_dropped() {
        let metrics = Arc::new(AlertMetrics::default());
        let pending = PendingAlerts::with_metrics(Arc::clone(&metrics));
        let outbox = Arc::new(Mutex::new(None));
        publish_session_alert(&outbox, &pending, SessionAlertSignal::default());
        assert_eq!(
            metrics.dropped_total(),
            1,
            "the gap policy still drops the transition, but it is no longer silent"
        );
        assert_eq!(metrics.retained_total(), 0);
        assert!(pending.is_empty());
    }

    #[test]
    fn a_running_heartbeat_never_displaces_a_retained_transition() {
        let (router, _slot, mut receiver) = alert_outbox_slot();
        let outbox = router.outbox().expect("test outbox");
        let pending = PendingAlerts::default();
        // Publish the monitor-owned buffer through the same handle the router
        // exposes to graceful shutdown.
        *router
            .retained_session_alerts
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(pending.clone());

        let heartbeat = SessionAlertSignal {
            phase: AlertPhase::Running.wire_value(),
            ..Default::default()
        };
        assert_eq!(router.retained_session_alert_count(), 0);
        pending.deliver_best_effort(&outbox, heartbeat.clone());
        assert!(
            receiver.try_recv().is_ok(),
            "with an empty retention queue the keepalive is sent directly"
        );
        assert_eq!(router.retained_session_alert_count(), 0);

        // While a real transition is retained, the keepalive is dropped instead
        // of being queued behind it or displacing it.
        pending.push(SessionAlertSignal {
            phase: AlertPhase::AwaitingApproval.wire_value(),
            ..Default::default()
        });
        pending.deliver_best_effort(&outbox, heartbeat);
        assert_eq!(
            router.retained_session_alert_count(),
            1,
            "a heartbeat must not enter or grow the retention queue"
        );
        assert!(
            receiver.try_recv().is_err(),
            "a heartbeat behind a retained transition is dropped, not sent out of order"
        );
        assert_eq!(
            router.discard_retained_session_alerts(),
            1,
            "shutdown still drains exactly the retained transition"
        );
    }

    #[test]
    fn a_running_heartbeat_is_dropped_when_the_transport_refuses_it() {
        let heartbeat = SessionAlertSignal {
            phase: AlertPhase::Running.wire_value(),
            ..Default::default()
        };

        // Full outbox: the keepalive is dropped, never retained.
        let (router, _slot, _receiver) = alert_outbox_slot();
        let (sender, mut receiver) = tokio::sync::mpsc::channel(1);
        router.set_outbox(
            sender,
            Arc::new(crate::transport::router::OverflowSignal::new()),
        );
        let outbox = router.outbox().expect("test outbox");
        assert!(
            outbox
                .send(super::super::Outbound::SessionAlert {
                    signal: SessionAlertSignal {
                        phase: AlertPhase::Completed.wire_value(),
                        ..Default::default()
                    }
                })
                .is_ok(),
            "the single outbox slot is filled by a real transition"
        );
        let pending = PendingAlerts::default();
        pending.deliver_best_effort(&outbox, heartbeat.clone());
        assert!(
            pending.is_empty(),
            "a keepalive refused by a full outbox is never retained for replay"
        );
        assert!(receiver.try_recv().is_ok());
        assert!(receiver.try_recv().is_err());

        // Closed outbox: same silent drop, no panic.
        let (router, _slot, _receiver) = alert_outbox_slot();
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        drop(receiver);
        router.set_outbox(
            sender,
            Arc::new(crate::transport::router::OverflowSignal::new()),
        );
        let outbox = router.outbox().expect("test outbox");
        let pending = PendingAlerts::default();
        pending.deliver_best_effort(&outbox, heartbeat.clone());
        assert!(pending.is_empty());

        // Closed retention queue: a keepalive observed after the shutdown drain
        // is dropped rather than retained or handed to the dying outbox.
        let (router, _slot, mut receiver) = alert_outbox_slot();
        let outbox = router.outbox().expect("test outbox");
        let pending = PendingAlerts::default();
        assert_eq!(pending.close_and_take_all(), 0);
        pending.deliver_best_effort(&outbox, heartbeat);
        assert!(pending.is_empty());
        assert!(receiver.try_recv().is_err());
    }

    /// A router whose outbox slot is shared with the test, plus the control
    /// receiver that observes the order the monitor and watch tasks produce.
    fn alert_outbox_slot() -> (
        HostRouter,
        Arc<Mutex<Option<Outbox>>>,
        tokio::sync::mpsc::Receiver<super::super::Outbound>,
    ) {
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path().join("hub"))).unwrap();
        let router = HostRouter::new(
            hub,
            "host-1",
            crate::transport::crypto::HostIdentity::generate(),
        );
        let (sender, receiver) = tokio::sync::mpsc::channel(8);
        let slot = Arc::clone(&router.outbox);
        router.set_outbox(
            sender,
            Arc::new(crate::transport::router::OverflowSignal::new()),
        );
        (router, slot, receiver)
    }

    /// Per-session ordering: a newer transition must not overtake a retained
    /// one while the monitor is flushing it to the outbox.
    ///
    /// A scheduler gate pauses the flush after the retained signal has left the
    /// pending queue but before it is enqueued. A watch task observing the
    /// withdrawal of the same alert must still arrive second; otherwise Access
    /// sees the withdrawal before the attention signal and re-derives an
    /// attention card for an approval the user already resolved.
    #[test]
    fn a_newer_transition_cannot_overtake_a_retained_one_during_flush() {
        let metrics = Arc::new(AlertMetrics::default());
        let pending = PendingAlerts::with_metrics(Arc::clone(&metrics));
        let route_key = session_route_key("fingerprint-1", "session-1");
        let awaiting = SessionAlertSignal {
            host_id: "host-1".into(),
            route_key: route_key.clone(),
            event_id: alert_event_id(
                &route_key,
                AlertPhase::AwaitingApproval,
                1_798_000_000_000,
                1,
            ),
            phase: AlertPhase::AwaitingApproval.wire_value(),
            pending_count: 1,
            timestamp_unix_ms: 1_798_000_000_000,
            relay_version: 6,
        };
        let withdrawal = SessionAlertSignal {
            event_id: alert_event_id(&route_key, AlertPhase::Running, 1_798_000_000_050, 2),
            phase: AlertPhase::Running.wire_value(),
            pending_count: 0,
            timestamp_unix_ms: 1_798_000_000_050,
            ..awaiting.clone()
        };
        pending.push(awaiting.clone());
        let (router, slot, mut receiver) = alert_outbox_slot();
        let outbox = router.outbox().expect("test outbox");

        // Pause the flush between removing the retained transition and handing
        // it to the outbox.
        let (popped_tx, popped_rx) = std::sync::mpsc::channel::<()>();
        let (release_tx, release_rx) = std::sync::mpsc::channel::<()>();
        let flush_outbox = outbox.clone();
        let flush_pending = pending.clone();
        let flush = std::thread::spawn(move || {
            flush_pending_alerts(&flush_pending, |outbound| {
                popped_tx
                    .send(())
                    .expect("signal the popped retained alert");
                release_rx.recv().expect("release the paused flush");
                flush_outbox.send(outbound)
            });
        });
        popped_rx
            .recv_timeout(Duration::from_secs(5))
            .expect("the retained alert must leave the pending queue");

        // A watch task observes the desktop resolving that approval while the
        // flush is paused.
        let (published_tx, published_rx) = std::sync::mpsc::channel::<()>();
        let publish_slot = Arc::clone(&slot);
        let publish_pending = pending.clone();
        let publish_withdrawal = withdrawal.clone();
        let publish = std::thread::spawn(move || {
            publish_session_alert(&publish_slot, &publish_pending, publish_withdrawal);
            let _ = published_tx.send(());
        });
        let published_early = published_rx.recv_timeout(Duration::from_secs(2)).is_ok();
        release_tx.send(()).expect("release the paused flush");
        flush.join().expect("flush thread");
        publish.join().expect("publish thread");

        let mut phases = Vec::new();
        while let Ok(outbound) = receiver.try_recv() {
            if let Outbound::SessionAlert { signal } = outbound {
                phases.push(signal.phase);
            }
        }
        assert_eq!(
            phases,
            vec![
                AlertPhase::AwaitingApproval.wire_value(),
                AlertPhase::Running.wire_value()
            ],
            "the retained awaiting_approval alert must precede its newer running withdrawal \
             (publisher completed before the flush resumed: {published_early})"
        );
        assert_eq!(metrics.retained_total(), 1);
        assert_eq!(metrics.replayed_total(), 1);
        assert_eq!(metrics.dropped_total(), 0);
    }

    /// Once graceful shutdown has closed the retained buffer, a transition
    /// observed concurrently is counted as dropped instead of being retained or
    /// handed to an outbox whose reader is gone.
    #[test]
    fn a_transition_after_the_shutdown_close_is_counted_as_dropped() {
        let metrics = Arc::new(AlertMetrics::default());
        let pending = PendingAlerts::with_metrics(Arc::clone(&metrics));
        pending.push(SessionAlertSignal {
            phase: 2,
            ..Default::default()
        });
        let (router, slot, mut receiver) = alert_outbox_slot();
        let outbox = router.outbox().expect("test outbox");

        assert_eq!(
            pending.close_and_take_all(),
            1,
            "the shutdown drain removes the retained transition"
        );
        assert_eq!(
            metrics.dropped_total(),
            0,
            "the caller records the single aggregate shutdown disposition"
        );

        pending.deliver_or_retain(
            &outbox,
            SessionAlertSignal {
                phase: 1,
                ..Default::default()
            },
        );
        assert_eq!(
            metrics.dropped_total(),
            1,
            "the closed gate counts a later observation as dropped"
        );
        assert_eq!(metrics.retained_total(), 1, "nothing new is retained");
        assert!(pending.is_empty(), "the closed queue stays empty");
        assert!(
            receiver.try_recv().is_err(),
            "the closed gate must not enqueue into the dying outbox"
        );

        // The watch-task path goes through the same closed gate.
        publish_session_alert(
            &slot,
            &pending,
            SessionAlertSignal {
                phase: 4,
                ..Default::default()
            },
        );
        assert_eq!(metrics.dropped_total(), 2);
        assert!(pending.is_empty());
        assert!(receiver.try_recv().is_err());
    }

    #[test]
    fn count_answerable_batches_aligns_with_core_batch_rules() {
        use crate::question::{
            NativeQuestionBatch, NativeQuestionContent, NativeQuestionItem, NativeQuestionPhase,
            QUESTION_DETAIL_BYTES,
        };

        let make_item = |id: &str| NativeQuestionItem {
            id: id.into(),
            question: "Pick one".into(),
            detail: None,
            header: None,
            options: Vec::new(),
            multi_select: false,
            intent: None,
        };
        let multi_question_batch = NativeQuestionBatch {
            native_id: "b1".into(),
            session: NativeSessionId("s1".into()),
            source_epoch: "e1".into(),
            native_guard: "g1".into(),
            version: 1,
            phase: NativeQuestionPhase::Open,
            answerable: true,
            questions: vec![make_item("q1"), make_item("q2"), make_item("q3")],
            deferred_content: None,
        };
        let unanswerable = NativeQuestionBatch {
            native_id: "b2".into(),
            answerable: false,
            ..multi_question_batch.clone()
        };
        let oversized_deferred = NativeQuestionBatch {
            native_id: "b3".into(),
            questions: Vec::new(),
            deferred_content: Some(NativeQuestionContent {
                serialized_bytes: QUESTION_DETAIL_BYTES + 10,
                minimum_wire_bytes: QUESTION_DETAIL_BYTES + 1,
            }),
            ..multi_question_batch.clone()
        };
        let readable_deferred = NativeQuestionBatch {
            native_id: "b4".into(),
            questions: Vec::new(),
            deferred_content: Some(NativeQuestionContent {
                serialized_bytes: 512,
                minimum_wire_bytes: 128,
            }),
            ..multi_question_batch.clone()
        };

        // One multi-question batch counts as 1, not 3; unanswerable and
        // oversized-deferred batches count as 0.
        assert_eq!(
            count_answerable_batches(&[
                multi_question_batch,
                unanswerable,
                oversized_deferred,
                readable_deferred,
            ]),
            2
        );
    }
}
