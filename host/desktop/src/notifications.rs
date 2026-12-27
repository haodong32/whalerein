//! Native OS notifications for the Hub.
//!
//! The tracking logic is deliberately independent of Tauri: it consumes a plain
//! snapshot, a [`Clock`] and a [`NotificationSink`], so the edge-triggered rules
//! can be unit tested without an application or a real OS banner. Only the
//! production sink and the event wiring below touch Tauri.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicU8, Ordering};
use std::sync::Arc;
use std::time::Duration;

use tauri::{AppHandle, Manager};
use tauri_plugin_notification::{NotificationExt, PermissionState};

/// Title shared by every Hub notification.
const NOTIFICATION_TITLE: &str = crate::build_info::display_name();
/// Body used when a waiting device reported no usable display name.
const PAIRING_FALLBACK: &str = "A device is waiting for pairing approval";
/// Body used when a shared Agent row has no usable label.
const FAULT_FALLBACK: &str = "A shared Agent needs attention";
/// Upper bound for a name interpolated into a notification body.
const MAX_NAME_CHARS: usize = 80;
/// A shared-Agent fault must persist this long before it is announced.
const FAULT_DEBOUNCE: Duration = Duration::from_millis(2_500);
/// Exact status string of a source whose agent identity keeps changing.
const IDENTITY_UNSTABLE_STATUS: &str = "identityUnstable";

const PERMISSION_UNKNOWN: u8 = 0;
const PERMISSION_GRANTED: u8 = 1;
const PERMISSION_DENIED: u8 = 2;

/// One notification, already reduced to the text the OS should show.
#[derive(Debug, Clone, PartialEq, Eq)]
pub(crate) struct DesktopNotification {
    pub title: String,
    pub body: String,
}

impl DesktopNotification {
    fn new(body: impl Into<String>) -> Self {
        Self {
            title: NOTIFICATION_TITLE.to_string(),
            body: body.into(),
        }
    }
}

/// Delivery boundary for notifications.
pub(crate) trait NotificationSink: Send + Sync {
    fn send(&self, note: DesktopNotification);
}

/// Sink that intentionally raises nothing.
///
/// Test binaries and isolated runs (`WHALEREIN_HUB_STATE_DIR`) are not the
/// interactive Hub, so they must never pop a real OS banner.
pub(crate) struct NoopSink;

impl NotificationSink for NoopSink {
    fn send(&self, _note: DesktopNotification) {}
}

/// Production sink backed by `tauri-plugin-notification`.
///
/// Permission is checked lazily on the first send and the answer is cached, so a
/// declined user is never re-prompted during this run. Desktop builds grant the
/// permission unconditionally, so the check is a harmless no-op there.
pub(crate) struct TauriNotificationSink<R: tauri::Runtime> {
    app: AppHandle<R>,
    permission: AtomicU8,
}

impl<R: tauri::Runtime> TauriNotificationSink<R> {
    pub(crate) fn new(app: AppHandle<R>) -> Self {
        Self {
            app,
            permission: AtomicU8::new(PERMISSION_UNKNOWN),
        }
    }

    fn permission_granted(&self) -> bool {
        match self.permission.load(Ordering::Relaxed) {
            PERMISSION_GRANTED => true,
            PERMISSION_DENIED => false,
            _ => {
                let granted = match self.app.notification().permission_state() {
                    Ok(PermissionState::Granted) => true,
                    Ok(_) => matches!(
                        self.app.notification().request_permission(),
                        Ok(PermissionState::Granted)
                    ),
                    Err(_) => false,
                };
                self.permission.store(
                    if granted {
                        PERMISSION_GRANTED
                    } else {
                        PERMISSION_DENIED
                    },
                    Ordering::Relaxed,
                );
                granted
            }
        }
    }
}

impl<R: tauri::Runtime> NotificationSink for TauriNotificationSink<R> {
    fn send(&self, note: DesktopNotification) {
        if !self.permission_granted() {
            return;
        }
        let _ = self
            .app
            .notification()
            .builder()
            .title(note.title)
            .body(note.body)
            .show();
    }
}

/// Monotonic timestamp handed to the tracker by an injected [`Clock`].
///
/// The tracker never reads a system clock itself, which keeps the debounce
/// deterministic in tests.
#[derive(Clone, Copy, Debug, PartialEq, Eq, PartialOrd, Ord)]
pub(crate) struct Instant(u64);

impl Instant {
    pub(crate) fn from_millis(millis: u64) -> Self {
        Self(millis)
    }

    fn elapsed_since(self, earlier: Self) -> Duration {
        Duration::from_millis(self.0.saturating_sub(earlier.0))
    }
}

/// Source of [`Instant`] values for the tracker.
pub(crate) trait Clock: Send + Sync {
    fn now(&self) -> Instant;
}

/// Production clock: a process-local monotonic origin.
pub(crate) struct SystemClock {
    origin: std::time::Instant,
}

impl SystemClock {
    fn new() -> Self {
        Self {
            origin: std::time::Instant::now(),
        }
    }
}

impl Clock for SystemClock {
    fn now(&self) -> Instant {
        Instant::from_millis(u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX))
    }
}

/// One pending standalone pairing claim, as the owner snapshot reports it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct PendingClaim {
    pub claim_id: String,
    pub display_name: String,
}

/// One Agent row as the sharing switches report it.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct AgentHealth {
    pub id: String,
    pub name: String,
    pub remote_enabled: bool,
    pub conflict: bool,
    pub status: String,
}

/// Plain input for one tracker pass.
#[derive(Clone, Debug, Default, PartialEq, Eq)]
pub(crate) struct NotificationInput {
    pub claims: Vec<PendingClaim>,
    pub agents: Vec<AgentHealth>,
}

impl NotificationInput {
    /// Project the owner snapshot and the Agent control rows onto the plain
    /// input the tracker consumes. No Tauri types cross this boundary.
    pub(crate) fn collect(
        owner: &whalerein_hub::OwnerSnapshot,
        sources: &[crate::commands::SourceView],
    ) -> Self {
        Self {
            claims: owner
                .pairing_requests
                .iter()
                .map(|request| PendingClaim {
                    claim_id: request.claim_id.clone(),
                    display_name: request.display_name.clone(),
                })
                .collect(),
            agents: sources
                .iter()
                .map(|source| AgentHealth {
                    id: source.id.clone(),
                    name: source.label.clone(),
                    remote_enabled: source.remote_enabled,
                    conflict: source.conflict,
                    status: source.status.clone(),
                })
                .collect(),
        }
    }
}

/// Fault classes that deserve an owner notification.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
enum FaultKind {
    Conflict,
    IdentityUnstable,
}

impl FaultKind {
    /// Classify one Agent row. Unshared rows never fault.
    fn classify(agent: &AgentHealth) -> Option<Self> {
        if !agent.remote_enabled {
            return None;
        }
        if agent.conflict {
            Some(Self::Conflict)
        } else if agent.status == IDENTITY_UNSTABLE_STATUS {
            Some(Self::IdentityUnstable)
        } else {
            None
        }
    }
}

/// One fault episode for a single Agent.
struct FaultEpisode {
    kind: FaultKind,
    first_seen: Instant,
    notified: bool,
}

/// Result of one tracker pass.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
pub(crate) struct Evaluation {
    /// How long to wait before re-evaluating a fault that is still inside its
    /// debounce window. `None` means nothing is pending.
    pub next_check: Option<Duration>,
}

/// Edge-triggered notification rules.
///
/// Pairing claims notify immediately and are deduplicated by `claim_id`; shared
/// Agent faults must survive a short debounce and then notify once per episode.
pub(crate) struct NotificationTracker {
    seen_claim_ids: HashSet<String>,
    faults: HashMap<String, FaultEpisode>,
    debounce: Duration,
}

impl Default for NotificationTracker {
    fn default() -> Self {
        Self::with_debounce(FAULT_DEBOUNCE)
    }
}

impl NotificationTracker {
    #[cfg(test)]
    pub(crate) fn new() -> Self {
        Self::default()
    }

    fn with_debounce(debounce: Duration) -> Self {
        Self {
            seen_claim_ids: HashSet::new(),
            faults: HashMap::new(),
            debounce,
        }
    }

    /// Feed one snapshot to the rules and report whether a delayed re-check is
    /// still owed.
    pub(crate) fn evaluate(
        &mut self,
        clock: &dyn Clock,
        input: NotificationInput,
        sink: &dyn NotificationSink,
    ) -> Evaluation {
        self.evaluate_pairing(&input, sink);
        let next_check = self.evaluate_faults(clock.now(), &input.agents, sink);
        Evaluation { next_check }
    }

    fn evaluate_pairing(&mut self, input: &NotificationInput, sink: &dyn NotificationSink) {
        let active: HashSet<&str> = input
            .claims
            .iter()
            .map(|claim| claim.claim_id.as_str())
            .collect();
        // Pruning before emitting lets a device that was removed and then asked
        // to pair again notify a second time.
        self.seen_claim_ids
            .retain(|id| active.contains(id.as_str()));
        for claim in &input.claims {
            if !self.seen_claim_ids.insert(claim.claim_id.clone()) {
                continue;
            }
            sink.send(DesktopNotification::new(pairing_body(&claim.display_name)));
        }
    }

    fn evaluate_faults(
        &mut self,
        now: Instant,
        agents: &[AgentHealth],
        sink: &dyn NotificationSink,
    ) -> Option<Duration> {
        let shared: HashSet<&str> = agents
            .iter()
            .filter(|agent| agent.remote_enabled)
            .map(|agent| agent.id.as_str())
            .collect();
        // Unsharing or losing an Agent re-arms its next fault episode.
        self.faults.retain(|id, _| shared.contains(id.as_str()));

        let mut next_check: Option<Duration> = None;
        for agent in agents.iter().filter(|agent| agent.remote_enabled) {
            let Some(kind) = FaultKind::classify(agent) else {
                // Healthy again: the next fault is a new episode.
                self.faults.remove(&agent.id);
                continue;
            };
            let episode = self.faults.entry(agent.id.clone()).or_insert(FaultEpisode {
                kind,
                first_seen: now,
                notified: false,
            });
            if episode.kind != kind {
                // A different fault class is a different episode.
                *episode = FaultEpisode {
                    kind,
                    first_seen: now,
                    notified: false,
                };
            }
            if episode.notified {
                continue;
            }
            let elapsed = now.elapsed_since(episode.first_seen);
            if elapsed >= self.debounce {
                sink.send(DesktopNotification::new(fault_body(&agent.name)));
                episode.notified = true;
            } else {
                let remaining = self.debounce - elapsed;
                next_check = Some(next_check.map_or(remaining, |current| current.min(remaining)));
            }
        }
        next_check
    }
}

/// Reduce a reported name to a safe, single-line, bounded fragment.
///
/// Control characters and whitespace runs are removed so a notification body
/// stays tidy; a name with no printable content yields `None`.
fn sanitize_name(raw: &str) -> Option<String> {
    let mut cleaned = String::with_capacity(raw.len());
    let mut pending_space = false;
    for ch in raw.chars() {
        if ch.is_whitespace() {
            pending_space = !cleaned.is_empty();
            continue;
        }
        if ch.is_control() {
            continue;
        }
        if pending_space {
            cleaned.push(' ');
            pending_space = false;
        }
        cleaned.push(ch);
    }
    let capped: String = cleaned.trim().chars().take(MAX_NAME_CHARS).collect();
    let capped = capped.trim_end();
    if capped.is_empty() {
        None
    } else {
        Some(capped.to_string())
    }
}

fn pairing_body(display_name: &str) -> String {
    match sanitize_name(display_name) {
        Some(name) => format!("{name} is waiting for pairing approval"),
        None => PAIRING_FALLBACK.to_string(),
    }
}

fn fault_body(label: &str) -> String {
    match sanitize_name(label) {
        Some(name) => format!("{name}: sharing needs attention"),
        None => FAULT_FALLBACK.to_string(),
    }
}

/// Window an application re-open should surface.
#[cfg(any(target_os = "macos", test))]
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub(crate) enum ReopenTarget {
    Pairing,
    Settings,
}

#[cfg(any(target_os = "macos", test))]
impl ReopenTarget {
    pub(crate) fn window_kind(self) -> crate::windows::WindowKind {
        match self {
            Self::Pairing => crate::windows::WindowKind::Pairing,
            Self::Settings => crate::windows::WindowKind::Settings,
        }
    }
}

/// Pure routing decision: a pending pairing claim owns the pairing window.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn reopen_target(pending_claims: bool) -> ReopenTarget {
    if pending_claims {
        ReopenTarget::Pairing
    } else {
        ReopenTarget::Settings
    }
}

/// Route an application re-open to the window that needs the owner.
#[cfg(any(target_os = "macos", test))]
pub(crate) fn route_reopen<R: tauri::Runtime>(app: &AppHandle<R>) {
    let pending = app
        .try_state::<crate::state::AppState>()
        .and_then(|state| state.owner_view().ok())
        .is_some_and(|owner| !owner.pairing_requests.is_empty());
    let _ = crate::windows::open(app, reopen_target(pending).window_kind());
}

/// Managed channel carrying snapshots already collected by the tray loop so
/// notifications never trigger a second redundant `source_views` discovery pass.
struct NotificationChannel {
    sender: tokio::sync::watch::Sender<Option<NotificationInput>>,
}

/// Publish one already-collected snapshot from the tray loop to the
/// notification worker. No-op before [`install`] registers the channel.
pub(crate) fn publish<R: tauri::Runtime>(app: &AppHandle<R>, input: NotificationInput) {
    if let Some(channel) = app.try_state::<NotificationChannel>() {
        let _ = channel.sender.send(Some(input));
    }
}

/// Install the notification channel and its worker task.
///
/// The tray loop feeds snapshots into [`publish`] on every refresh so normal
/// state updates reuse the tray's `source_views` pass with zero duplicate
/// discovery. Only when a fault debounce timer expires without an intervening
/// tray snapshot does the worker perform a single targeted refresh itself.
pub(crate) fn install(app: &tauri::AppHandle) {
    let (sender, receiver) = tokio::sync::watch::channel(None);
    app.manage(NotificationChannel { sender });
    spawn_worker(app.clone(), receiver, production_sink(app));
}

/// One fetch result for [`run_worker_loop`].
enum WorkerPoll {
    Input(NotificationInput),
    Skip,
    #[cfg(test)]
    Stop,
}

/// Start the worker task for any Tauri runtime.
fn spawn_worker<R: tauri::Runtime>(
    app: AppHandle<R>,
    receiver: tokio::sync::watch::Receiver<Option<NotificationInput>>,
    sink: Arc<dyn NotificationSink>,
) {
    tauri::async_runtime::spawn(async move {
        let clock = SystemClock::new();
        run_worker_loop(
            receiver,
            &clock,
            FAULT_DEBOUNCE,
            move || {
                let app = app.clone();
                async move {
                    let Some(state) = app.try_state::<crate::state::AppState>() else {
                        return WorkerPoll::Skip;
                    };
                    match notification_input(state.inner()).await {
                        Some(input) => WorkerPoll::Input(input),
                        None => WorkerPoll::Skip,
                    }
                }
            },
            sink.as_ref(),
        )
        .await;
    });
}

/// Event-driven worker loop: consumes pushed snapshots from the tray without
/// redundant `source_views` queries, and sleeps until the nearest pending fault
/// debounce deadline via `tokio::select!`. When a deadline fires without a new
/// pushed snapshot, `fetch_on_timeout` reads fresh state once.
async fn run_worker_loop<F, Fut>(
    mut receiver: tokio::sync::watch::Receiver<Option<NotificationInput>>,
    clock: &dyn Clock,
    debounce: Duration,
    mut fetch_on_timeout: F,
    sink: &dyn NotificationSink,
) where
    F: FnMut() -> Fut,
    Fut: std::future::Future<Output = WorkerPoll>,
{
    let mut tracker = NotificationTracker::with_debounce(debounce);
    let mut next_deadline: Option<tokio::time::Instant> = None;
    loop {
        let pushed = match next_deadline {
            Some(deadline) => {
                tokio::select! {
                    changed = receiver.changed() => {
                        if changed.is_err() {
                            break;
                        }
                        receiver.borrow_and_update().clone()
                    }
                    _ = tokio::time::sleep_until(deadline) => None,
                }
            }
            None => {
                if receiver.changed().await.is_err() {
                    break;
                }
                receiver.borrow_and_update().clone()
            }
        };
        let input = match pushed {
            Some(input) => input,
            None => match fetch_on_timeout().await {
                WorkerPoll::Input(input) => input,
                WorkerPoll::Skip => {
                    next_deadline = None;
                    continue;
                }
                #[cfg(test)]
                WorkerPoll::Stop => break,
            },
        };
        let evaluation = tracker.evaluate(clock, input, sink);
        next_deadline = evaluation
            .next_check
            .map(|delay| tokio::time::Instant::now() + delay);
    }
}

/// Sink for this process: never a real banner for tests or isolated runs.
fn production_sink<R: tauri::Runtime>(app: &AppHandle<R>) -> Arc<dyn NotificationSink> {
    if cfg!(test) || std::env::var_os("WHALEREIN_HUB_STATE_DIR").is_some() {
        return Arc::new(NoopSink);
    }
    Arc::new(TauriNotificationSink::new(app.clone()))
}

/// Snapshot the Hub state for one evaluation pass.
///
/// An unavailable runtime or a discovery error means there is
/// nothing trustworthy to act on, so the pass is skipped instead of notifying
/// or panicking.
async fn notification_input(state: &crate::state::AppState) -> Option<NotificationInput> {
    let owner = state.owner_view().ok()?;
    let sources = crate::commands::source_views(state).await.ok()?;
    Some(NotificationInput::collect(&owner, &sources))
}

#[cfg(test)]
mod tests {
    use std::sync::Mutex;

    use super::*;

    /// Sink that records every notification in order.
    #[derive(Default)]
    struct RecordingSink {
        notes: Mutex<Vec<DesktopNotification>>,
    }

    impl RecordingSink {
        fn notes(&self) -> Vec<DesktopNotification> {
            self.notes.lock().unwrap().clone()
        }
    }

    impl NotificationSink for RecordingSink {
        fn send(&self, note: DesktopNotification) {
            self.notes.lock().unwrap().push(note);
        }
    }

    /// Manually advanced clock so the debounce is deterministic.
    struct ManualClock {
        now: Mutex<Instant>,
    }

    impl ManualClock {
        fn new() -> Self {
            Self {
                now: Mutex::new(Instant::from_millis(0)),
            }
        }

        fn advance(&self, millis: u64) {
            let mut now = self.now.lock().unwrap();
            *now = Instant(now.0 + millis);
        }
    }

    impl Clock for ManualClock {
        fn now(&self) -> Instant {
            *self.now.lock().unwrap()
        }
    }

    fn input(claims: &[(&str, &str)], agents: Vec<AgentHealth>) -> NotificationInput {
        NotificationInput {
            claims: claims
                .iter()
                .map(|(claim_id, display_name)| PendingClaim {
                    claim_id: (*claim_id).to_string(),
                    display_name: (*display_name).to_string(),
                })
                .collect(),
            agents,
        }
    }

    fn agent(
        id: &str,
        name: &str,
        remote_enabled: bool,
        conflict: bool,
        status: &str,
    ) -> AgentHealth {
        AgentHealth {
            id: id.to_string(),
            name: name.to_string(),
            remote_enabled,
            conflict,
            status: status.to_string(),
        }
    }

    fn shared_agent(id: &str, name: &str, conflict: bool, status: &str) -> AgentHealth {
        agent(id, name, true, conflict, status)
    }

    fn unshared_agent(id: &str, name: &str, conflict: bool, status: &str) -> AgentHealth {
        agent(id, name, false, conflict, status)
    }

    fn healthy_input(agents: Vec<AgentHealth>) -> NotificationInput {
        input(&[], agents)
    }

    #[test]
    fn new_pairing_claim_notifies_once_and_dedups_repeated_polls() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();

        tracker.evaluate(&clock, input(&[("claim-1", "iPhone")], vec![]), &sink);
        tracker.evaluate(&clock, input(&[("claim-1", "iPhone")], vec![]), &sink);
        assert_eq!(
            sink.notes(),
            vec![DesktopNotification {
                title: crate::build_info::display_name().into(),
                body: "iPhone is waiting for pairing approval".into(),
            }]
        );

        // A second waiting device is a new claim and notifies.
        tracker.evaluate(
            &clock,
            input(&[("claim-1", "iPhone"), ("claim-2", "Pixel")], vec![]),
            &sink,
        );
        assert_eq!(sink.notes().len(), 2);

        // Pruning lets a claim that was decided and later re-requested notify.
        tracker.evaluate(&clock, input(&[], vec![]), &sink);
        tracker.evaluate(&clock, input(&[("claim-1", "iPhone")], vec![]), &sink);
        assert_eq!(sink.notes().len(), 3);
        assert_eq!(
            sink.notes().last().unwrap().body,
            "iPhone is waiting for pairing approval"
        );
    }

    #[test]
    fn pairing_claim_sanitizes_control_chars_and_falls_back_on_empty_name() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();

        tracker.evaluate(
            &clock,
            input(&[("claim-1", "  Alice\u{0}\n\t  iPhone  ")], vec![]),
            &sink,
        );
        assert_eq!(
            sink.notes().last().unwrap().body,
            "Alice iPhone is waiting for pairing approval"
        );

        tracker.evaluate(
            &clock,
            input(&[("claim-2", "\u{7}\n\t  "), ("claim-3", "")], vec![]),
            &sink,
        );
        let notes = sink.notes();
        assert_eq!(notes.len(), 3);
        assert_eq!(notes[1].body, PAIRING_FALLBACK);
        assert_eq!(notes[2].body, PAIRING_FALLBACK);

        // Over-long names are capped instead of growing the body without bound.
        let long = "x".repeat(MAX_NAME_CHARS * 2);
        tracker.evaluate(&clock, input(&[("claim-4", long.as_str())], vec![]), &sink);
        assert_eq!(
            sink.notes().last().unwrap().body,
            format!(
                "{} is waiting for pairing approval",
                "x".repeat(MAX_NAME_CHARS)
            )
        );
    }

    #[test]
    fn shared_agent_transient_fault_within_debounce_does_not_notify() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();
        let faulting = || healthy_input(vec![shared_agent("agent-1", "DSH", true, "ready")]);

        // First sighting starts the debounce window.
        let evaluation = tracker.evaluate(&clock, faulting(), &sink);
        assert_eq!(evaluation.next_check, Some(FAULT_DEBOUNCE));
        assert!(sink.notes().is_empty());

        // Still faulting but well inside the window: no notification yet.
        clock.advance(1_000);
        let evaluation = tracker.evaluate(&clock, faulting(), &sink);
        assert_eq!(evaluation.next_check, Some(Duration::from_millis(1_500)));
        assert!(sink.notes().is_empty());

        // Recovery before the window elapses re-arms and stays silent.
        clock.advance(500);
        let evaluation = tracker.evaluate(
            &clock,
            healthy_input(vec![shared_agent("agent-1", "DSH", false, "ready")]),
            &sink,
        );
        assert_eq!(evaluation.next_check, None);
        assert!(sink.notes().is_empty());

        // A transient restart right after recovery starts a fresh window.
        tracker.evaluate(&clock, faulting(), &sink);
        clock.advance(2_000);
        let evaluation = tracker.evaluate(&clock, faulting(), &sink);
        assert_eq!(evaluation.next_check, Some(Duration::from_millis(500)));
        assert!(sink.notes().is_empty());
    }

    #[test]
    fn shared_agent_persistent_fault_notifies_once_and_rearms_after_recovery() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();
        let conflict = || healthy_input(vec![shared_agent("agent-1", "DSH", true, "ready")]);

        tracker.evaluate(&clock, conflict(), &sink);
        assert!(sink.notes().is_empty());
        clock.advance(FAULT_DEBOUNCE.as_millis() as u64);
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(
            sink.notes(),
            vec![DesktopNotification {
                title: crate::build_info::display_name().into(),
                body: "DSH: sharing needs attention".into(),
            }]
        );

        // A lingering fault is one episode: no repeated banners.
        clock.advance(60_000);
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(sink.notes().len(), 1);

        // Recovering re-arms the rule.
        tracker.evaluate(
            &clock,
            healthy_input(vec![shared_agent("agent-1", "DSH", false, "ready")]),
            &sink,
        );
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(sink.notes().len(), 1);
        clock.advance(FAULT_DEBOUNCE.as_millis() as u64);
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(sink.notes().len(), 2);

        // Unsharing also re-arms it.
        tracker.evaluate(
            &clock,
            healthy_input(vec![unshared_agent("agent-1", "DSH", false, "ready")]),
            &sink,
        );
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(sink.notes().len(), 2);
        clock.advance(FAULT_DEBOUNCE.as_millis() as u64);
        tracker.evaluate(&clock, conflict(), &sink);
        assert_eq!(sink.notes().len(), 3);
    }

    #[test]
    fn unshared_agent_fault_never_notifies() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();
        let unshared = || {
            healthy_input(vec![unshared_agent(
                "agent-1",
                "DSH",
                true,
                IDENTITY_UNSTABLE_STATUS,
            )])
        };

        let evaluation = tracker.evaluate(&clock, unshared(), &sink);
        assert_eq!(evaluation.next_check, None);
        clock.advance(60_000);
        let evaluation = tracker.evaluate(&clock, unshared(), &sink);
        assert_eq!(evaluation.next_check, None);
        assert!(sink.notes().is_empty());
    }

    #[test]
    fn reopen_routes_to_pairing_window_when_claims_pending() {
        assert_eq!(reopen_target(true), ReopenTarget::Pairing);
        assert!(matches!(
            reopen_target(true).window_kind(),
            crate::windows::WindowKind::Pairing
        ));
        assert_eq!(reopen_target(false), ReopenTarget::Settings);
        assert!(matches!(
            reopen_target(false).window_kind(),
            crate::windows::WindowKind::Settings
        ));
    }

    #[test]
    fn collector_projects_agent_rows_without_tauri_types() {
        let owner = whalerein_hub::OwnerSnapshot::default();
        let source = crate::commands::SourceView {
            id: "agent-1".into(),
            product: "dsh".into(),
            label: "DSH".into(),
            agent_id: None,
            profile: None,
            clients: 0,
            conflict: true,
            status: IDENTITY_UNSTABLE_STATUS.into(),
            remote_enabled: true,
            can_toggle: true,
            read_only: false,
            detail: None,
            capabilities: Vec::new(),
            app_server: None,
        };

        let projected = NotificationInput::collect(&owner, &[source]);
        assert!(projected.claims.is_empty());
        assert_eq!(
            projected.agents,
            vec![AgentHealth {
                id: "agent-1".into(),
                name: "DSH".into(),
                remote_enabled: true,
                conflict: true,
                status: IDENTITY_UNSTABLE_STATUS.into(),
            }]
        );
    }

    #[test]
    fn identity_unstable_is_a_debounced_fault() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();

        let unstable = || {
            healthy_input(vec![shared_agent(
                "agent-1",
                "Codex",
                false,
                IDENTITY_UNSTABLE_STATUS,
            )])
        };
        let evaluation = tracker.evaluate(&clock, unstable(), &sink);
        assert_eq!(evaluation.next_check, Some(FAULT_DEBOUNCE));
        assert!(sink.notes().is_empty());
        clock.advance(FAULT_DEBOUNCE.as_millis() as u64);
        tracker.evaluate(&clock, unstable(), &sink);
        assert_eq!(
            sink.notes().last().unwrap().body,
            "Codex: sharing needs attention"
        );
    }

    #[test]
    fn system_clock_advances_and_sanitizer_bounds_names() {
        let clock = SystemClock::new();
        let first = clock.now();
        assert!(clock.now() >= first);
        assert_eq!(sanitize_name(" \u{0}\u{7} "), None);
        assert_eq!(
            sanitize_name(&format!("{} tail", "y".repeat(MAX_NAME_CHARS))),
            Some("y".repeat(MAX_NAME_CHARS))
        );
    }

    #[test]
    fn fault_classification_ignores_unshared_rows() {
        assert_eq!(
            FaultKind::classify(&unshared_agent("agent-1", "DSH", true, "ready")),
            None
        );
        assert_eq!(
            FaultKind::classify(&shared_agent("agent-1", "DSH", false, "ready")),
            None
        );
        assert_eq!(
            FaultKind::classify(&shared_agent("agent-1", "DSH", true, "ready")),
            Some(FaultKind::Conflict)
        );
        assert_eq!(
            FaultKind::classify(&shared_agent(
                "agent-1",
                "DSH",
                false,
                IDENTITY_UNSTABLE_STATUS
            )),
            Some(FaultKind::IdentityUnstable)
        );
    }

    #[test]
    fn fault_kind_change_restarts_the_debounce_and_empty_label_falls_back() {
        let clock = ManualClock::new();
        let sink = RecordingSink::default();
        let mut tracker = NotificationTracker::new();

        // A conflict starts one episode.
        tracker.evaluate(
            &clock,
            healthy_input(vec![shared_agent("agent-1", "DSH", true, "ready")]),
            &sink,
        );
        clock.advance(2_000);
        // The same source now reports a different fault class: a new episode
        // must start its own debounce window instead of firing immediately.
        let evaluation = tracker.evaluate(
            &clock,
            healthy_input(vec![shared_agent(
                "agent-1",
                "",
                false,
                IDENTITY_UNSTABLE_STATUS,
            )]),
            &sink,
        );
        assert_eq!(evaluation.next_check, Some(FAULT_DEBOUNCE));
        assert!(sink.notes().is_empty());

        clock.advance(FAULT_DEBOUNCE.as_millis() as u64);
        tracker.evaluate(
            &clock,
            healthy_input(vec![shared_agent(
                "agent-1",
                "",
                false,
                IDENTITY_UNSTABLE_STATUS,
            )]),
            &sink,
        );
        assert_eq!(sink.notes().last().unwrap().body, FAULT_FALLBACK);
    }

    #[test]
    fn production_sink_stays_silent_in_tests() {
        let app = crate::test_support::MockApp::new();
        let sink = production_sink(&app.handle());
        // `cfg!(test)` selects the no-op sink: this must not touch the OS.
        sink.send(DesktopNotification::new("never shown"));
    }

    #[tokio::test]
    async fn notification_input_skips_a_state_without_a_runtime() {
        let idle = crate::test_support::MockApp::new();
        assert!(notification_input(idle.state().inner()).await.is_none());

        let (app, _runtime) = crate::test_support::standalone_app().await;
        let input = notification_input(app.state().inner())
            .await
            .expect("running state projects an input");
        assert!(input.claims.is_empty());
        assert!(input.agents.is_empty());
    }

    #[test]
    fn tauri_sink_caches_the_platform_permission() {
        // Desktop grants notification permission without prompting, so checking
        // it is safe and must be cached instead of re-requested per event.
        let app = tauri::test::mock_builder()
            .plugin(tauri_plugin_notification::init())
            .build(tauri::test::mock_context(tauri::test::noop_assets()))
            .expect("mock notification application");
        let sink = TauriNotificationSink::new(app.handle().clone());
        assert!(sink.permission_granted());
        assert!(sink.permission_granted());
    }

    #[tokio::test]
    async fn spawn_worker_handles_published_snapshots_and_missing_runtime() {
        let app = crate::test_support::MockApp::new();
        let (sender, receiver) = tokio::sync::watch::channel(None);
        app.handle().manage(NotificationChannel { sender });
        let sink = Arc::new(RecordingSink::default());
        spawn_worker(app.handle(), receiver, sink.clone());

        publish(
            &app.handle(),
            NotificationInput {
                claims: vec![PendingClaim {
                    claim_id: "claim-1".to_string(),
                    display_name: "Phone".to_string(),
                }],
                agents: Vec::new(),
            },
        );
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while sink.notes().is_empty() && tokio::time::Instant::now() < deadline {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
        assert_eq!(sink.notes().len(), 1);
        assert_eq!(
            sink.notes()[0].body,
            "Phone is waiting for pairing approval"
        );
    }

    #[test]
    fn reopen_opens_the_settings_window_on_a_mock_app() {
        let app = crate::test_support::MockApp::new();
        route_reopen(&app.handle());
        assert!(app.handle().get_webview_window("settings").is_some());
    }

    #[tokio::test(start_paused = true)]
    async fn worker_loop_delivers_pairing_during_debounce_and_preserves_staggered_faults() {
        /// Clock backed by Tokio's paused virtual time so `tokio::time::advance`
        /// drives both the tracker's debounce math and `sleep_until` deterministically.
        struct TokioClock {
            origin: tokio::time::Instant,
        }

        impl Clock for TokioClock {
            fn now(&self) -> Instant {
                Instant::from_millis(
                    u64::try_from(self.origin.elapsed().as_millis()).unwrap_or(u64::MAX),
                )
            }
        }

        let (sender, receiver) = tokio::sync::watch::channel(None);
        let clock = Arc::new(TokioClock {
            origin: tokio::time::Instant::now(),
        });
        let sink = Arc::new(RecordingSink::default());
        let timeout_fetches = Arc::new(std::sync::atomic::AtomicUsize::new(0));
        let current = Arc::new(Mutex::new(Some(healthy_input(vec![shared_agent(
            "agent-a", "DSH", true, "ready",
        )]))));

        let worker_clock = Arc::clone(&clock);
        let worker_sink = Arc::clone(&sink);
        let worker_input = Arc::clone(&current);
        let worker_fetches = Arc::clone(&timeout_fetches);
        let handle = tokio::spawn(async move {
            run_worker_loop(
                receiver,
                worker_clock.as_ref(),
                Duration::from_millis(80),
                move || {
                    worker_fetches.fetch_add(1, Ordering::SeqCst);
                    let snapshot = worker_input.lock().unwrap().clone();
                    async move {
                        match snapshot {
                            Some(input) => WorkerPoll::Input(input),
                            None => WorkerPoll::Stop,
                        }
                    }
                },
                worker_sink.as_ref(),
            )
            .await;
        });

        // t=0: agent-a enters conflict (80ms debounce) via tray push (0 timeout fetches).
        tokio::task::yield_now().await;
        let initial = current.lock().unwrap().clone();
        sender.send(initial).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(timeout_fetches.load(Ordering::SeqCst), 0);

        tokio::time::advance(Duration::from_millis(30)).await;
        tokio::task::yield_now().await;
        assert!(sink.notes().is_empty(), "agent-a must still be debouncing");

        // t=30ms: a pairing request AND a second staggered fault (agent-b)
        // arrive via tray push while agent-a is mid-debounce. The pairing
        // request fires immediately with 0 extra timeout fetches.
        let second = NotificationInput {
            claims: vec![PendingClaim {
                claim_id: "claim-fast".to_string(),
                display_name: "Alice's iPhone".to_string(),
            }],
            agents: vec![
                shared_agent("agent-a", "DSH", true, "ready"),
                shared_agent("agent-b", "Codex", true, "ready"),
            ],
        };
        *current.lock().unwrap() = Some(second.clone());
        sender.send(Some(second)).unwrap();
        tokio::task::yield_now().await;
        assert_eq!(timeout_fetches.load(Ordering::SeqCst), 0);
        let bodies: Vec<String> = sink.notes().into_iter().map(|note| note.body).collect();
        assert_eq!(
            bodies,
            vec!["Alice's iPhone is waiting for pairing approval"]
        );

        // t=30ms -> t=90ms: agent-a's 80ms debounce expires; worker performs
        // one timeout fetch and arms the remaining deadline for agent-b.
        tokio::time::advance(Duration::from_millis(60)).await;
        tokio::task::yield_now().await;
        assert_eq!(timeout_fetches.load(Ordering::SeqCst), 1);
        let bodies: Vec<String> = sink.notes().into_iter().map(|note| note.body).collect();
        assert_eq!(
            bodies,
            vec![
                "Alice's iPhone is waiting for pairing approval",
                "DSH: sharing needs attention",
            ]
        );

        // t=90ms -> t=120ms: agent-b's staggered 80ms debounce (30ms + 80ms = 110ms)
        // fires with no further pushed snapshots.
        tokio::time::advance(Duration::from_millis(30)).await;
        tokio::task::yield_now().await;
        assert_eq!(timeout_fetches.load(Ordering::SeqCst), 2);
        let bodies: Vec<String> = sink.notes().into_iter().map(|note| note.body).collect();
        assert_eq!(
            bodies,
            vec![
                "Alice's iPhone is waiting for pairing approval",
                "DSH: sharing needs attention",
                "Codex: sharing needs attention",
            ]
        );

        drop(sender);
        handle.await.unwrap();
    }
}
