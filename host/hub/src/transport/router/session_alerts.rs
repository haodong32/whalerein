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
//! `running` is coalesced to at most one signal per 15 seconds per session.
//! Attention and terminal transitions are sent immediately, including the
//! transition that withdraws an alert after a desktop user resolves the pending
//! approval or question.

use std::collections::{BTreeMap, BTreeSet};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, Instant};

use sha2::{Digest, Sha256};
use tokio::task::JoinHandle;

use whalerein_proto::SessionAlertSignal;

use crate::adapter::AttachedInstance;
use crate::router::{AlertTarget, Hub};
use crate::types::{Interests, LiveUpdate, NativeSessionId, SourceEvent};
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
/// How often the monitor reconciles its watch set with the live session set.
pub(crate) const DEFAULT_TICK: Duration = Duration::from_secs(1);
/// Bound on one adapter inventory read inside the detector.
const QUERY_TIMEOUT: Duration = Duration::from_secs(2);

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
    pub(crate) fn new(route_key: impl Into<String>, throttle: Duration) -> Self {
        Self {
            route_key: route_key.into(),
            throttle,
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

    #[cfg(test)]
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

    /// Replace the approval/question counts after an inventory refresh.
    pub(crate) fn set_counts(&mut self, approvals: u32, questions: u32) {
        self.approvals = approvals;
        self.questions = questions;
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
}

/// Configuration of the background monitor. Tests use shorter intervals.
#[derive(Clone, Debug)]
pub struct SessionAlertConfig {
    /// Reconciliation tick between the live session set and the watch set.
    pub tick: Duration,
    /// Per-session `running` coalescing window.
    pub running_throttle: Duration,
    /// Bound on one adapter inventory read.
    pub query_timeout: Duration,
}

impl Default for SessionAlertConfig {
    fn default() -> Self {
        Self {
            tick: DEFAULT_TICK,
            running_throttle: RUNNING_THROTTLE,
            query_timeout: QUERY_TIMEOUT,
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
        let host_id = self.host_id.clone();
        let fingerprint = self.fingerprint();
        runtime.spawn(async move {
            run_session_alert_monitor(hub, outbox, host_id, fingerprint, config).await;
        });
    }
}

/// One router's monitor run loop.
async fn run_session_alert_monitor(
    hub: Weak<Hub>,
    outbox: Arc<Mutex<Option<Outbox>>>,
    host_id: String,
    fingerprint: String,
    config: SessionAlertConfig,
) {
    let mut tasks: BTreeMap<String, JoinHandle<()>> = BTreeMap::new();
    let mut ticker = tokio::time::interval(config.tick.max(Duration::from_millis(1)));
    ticker.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
    loop {
        ticker.tick().await;
        let Some(upgraded) = hub.upgrade() else {
            break;
        };
        // Without a connected Access transport there is nowhere to forward a
        // transition; keep the detector idle instead of watching every session.
        let connected = outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        if !connected {
            for (_, task) in std::mem::take(&mut tasks) {
                task.abort();
            }
            continue;
        }
        let targets = upgraded.alert_targets().unwrap_or_default();
        let mut wanted = BTreeSet::new();
        for target in targets {
            let key = target.key();
            wanted.insert(key.clone());
            if let Some(existing) = tasks.get(&key) {
                if !existing.is_finished() {
                    continue;
                }
            }
            let task_hub = Arc::downgrade(&upgraded);
            let task_outbox = Arc::clone(&outbox);
            let task_host_id = host_id.clone();
            let task_fingerprint = fingerprint.clone();
            let task_config = config.clone();
            let handle = tokio::spawn(async move {
                run_session_alert_watch(
                    task_hub,
                    task_outbox,
                    task_host_id,
                    task_fingerprint,
                    target,
                    task_config,
                )
                .await;
            });
            tasks.insert(key, handle);
        }
        tasks.retain(|key, task| {
            if wanted.contains(key) {
                return true;
            }
            task.abort();
            false
        });
    }
    for (_, task) in tasks {
        task.abort();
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
    );
    if let Some(inputs) = read_alert_inputs(&attached, &native, config.query_timeout).await {
        tracker.baseline(inputs);
    }
    let mut events = stream.events;
    loop {
        let Some(event) = events.recv().await else {
            return;
        };
        let now = Instant::now();
        let now_ms = now_unix_ms();
        let signal = match event {
            SourceEvent::RunPhaseChanged { running, .. } => {
                let was_running = tracker.note_running(running);
                if !running && was_running {
                    tracker.note_turn_ended();
                }
                tracker.observe(now, now_ms)
            }
            SourceEvent::Live {
                update: LiveUpdate::Ended { committed, .. },
                ..
            } => {
                tracker.note_live_ended(committed);
                None
            }
            SourceEvent::ApprovalRequested(_)
            | SourceEvent::ApprovalResolved { .. }
            | SourceEvent::QuestionRequested(_)
            | SourceEvent::QuestionResolved { .. }
            | SourceEvent::QuestionsChanged { .. } => {
                match read_attention_counts(&attached, &native, config.query_timeout).await {
                    Some((approvals, questions)) => {
                        tracker.set_counts(approvals, questions);
                        tracker.observe(now, now_ms)
                    }
                    None => None,
                }
            }
            SourceEvent::SessionWithdrawn { .. } => return,
            SourceEvent::Gap { .. } => {
                // A source gap can hide transitions. Re-baseline silently
                // instead of raising an alert for state the detector missed.
                if let Some(inputs) =
                    read_alert_inputs(&attached, &native, config.query_timeout).await
                {
                    tracker.baseline(inputs);
                }
                None
            }
            _ => None,
        };
        if let Some(mut signal) = signal {
            signal.host_id.clone_from(&host_id);
            publish_session_alert(&outbox, signal);
        }
    }
}

/// Read pending approval and question counts independently of runtime state.
async fn read_attention_counts(
    attached: &Arc<AttachedInstance>,
    native: &NativeSessionId,
    timeout: Duration,
) -> Option<(u32, u32)> {
    let approvals =
        tokio::time::timeout(timeout, attached.connection.approvals(Some(native))).await;
    let approvals = match approvals {
        Ok(Ok(items)) => count_unexpired(items.iter().map(|item| item.expires_at_unix_ms)),
        Ok(Err(_)) => 0,
        Err(_) => return None,
    };
    let questions =
        tokio::time::timeout(timeout, attached.connection.questions(Some(native))).await;
    let questions = match questions {
        Ok(Ok(items)) => count_unexpired(items.iter().map(|item| item.expires_at_unix_ms)),
        Ok(Err(_)) => 0,
        Err(_) => return None,
    };
    Some((approvals, questions))
}

/// Read one consistent activity-input snapshot from the adapter.
///
/// Approval and question inventory calls are independent and bounded; a source
/// that does not implement them contributes zero pending items instead of
/// failing the whole read.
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

/// Hand one signal to the transport outbox. A missing outbox (no connected
/// Access transport) drops the signal; the control outbox never blocks the
/// caller.
fn publish_session_alert(outbox: &Arc<Mutex<Option<Outbox>>>, signal: SessionAlertSignal) {
    let outbox = outbox
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone();
    if let Some(outbox) = outbox {
        let _ = outbox.send(super::Outbound::SessionAlert { signal });
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn inputs(approvals: u32, questions: u32, running: bool) -> AlertInputs {
        AlertInputs {
            approvals,
            questions,
            running,
        }
    }

    #[test]
    fn route_key_matches_the_client_core_derivation() {
        let tracker = SessionAlertTracker::new("route-key-value", RUNNING_THROTTLE);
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
        let mut tracker = SessionAlertTracker::new("route", RUNNING_THROTTLE);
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
        let mut tracker = SessionAlertTracker::new("route", RUNNING_THROTTLE);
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
        let mut tracker = SessionAlertTracker::new("route", Duration::from_secs(15));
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
    fn terminal_outcome_tracks_the_attempt_commit() {
        let now = Instant::now();
        let mut tracker = SessionAlertTracker::new("route", RUNNING_THROTTLE);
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
}
