//! `AppController`: the one entry point every platform shell calls.
//!
//! The controller owns the stores, resolves policy, performs Core I/O through
//! [`CoreBackend`] and publishes two update channels: store snapshots for
//! structural changes and [`LiveDelta`] values for token output.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api::{
    Cancellation, CommandHandle, CoreError, CoreResult, CreateSessionInput, DownloadOutcome,
    DownloadProgress, InputKind, InvitationPreflight, ObservationInterests, PairingDecision,
    PairingOutcome, PairingPrompt, PendingQueueAction, QuestionAnswer, SendReply,
    SessionCapabilities, SessionEvent, WaitObservation, WaitReason,
};
use tokio::sync::mpsc;
use tokio_util::sync::CancellationToken;

use crate::app_state::action::AppAction;
use crate::app_state::backend::{
    AttachmentRequest, CachedAgentLookup, CoreBackend, SendFollowResult,
};
use crate::app_state::delta::LiveDelta;
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::observer::{
    AppEvent, AppEventReceiver, AppObserver, ObserverHub, SubscriptionHandle,
};
use crate::app_state::policy::{
    effective_idle_delivery, effective_running_delivery, resolve_delivery, CapabilityProjection,
};
use crate::app_state::scope::AccountScope;
use crate::app_state::scope::ScopeToken;
use crate::app_state::snapshot::{
    AccessState, AppAttachmentDescriptor, AppCachedMessageEvidence, AppCommandStatus,
    AppDeliveryChoice, AppMessageRead, AppMessageReference, AppRetainedOperation, AppSendReply,
    AppSessionDetail, QuestionAnswerInput, RetainedOperationKind, SessionRef, StoreScope,
    StoreSnapshot, WaitPhase,
};
use crate::app_state::stores::conversation::core_queue_action;
use crate::app_state::stores::AppState;
use crate::app_state::timeline::item_from_message;

#[derive(Clone)]
struct ScopedConversationTarget {
    session: SessionRef,
    generation: u64,
}

tokio::task_local! {
    /// The generation-bound target of a scoped dispatch. Conversation handlers
    /// resolve their scope through this value so a check made at dispatch entry
    /// cannot be separated from the target used after an await.
    static SCOPED_CONVERSATION: ScopedConversationTarget;
}

/// Cross-platform clock so optimistic timestamps stay deterministic in tests.
pub trait Clock: Send + Sync + 'static {
    fn now_unix_ms(&self) -> i64;
}

/// Wall clock used by production shells.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    }
}

/// Deterministic clock for scenarios and CLI replay.
#[derive(Debug)]
pub struct FixedClock {
    now: AtomicI64,
}

impl FixedClock {
    pub fn new(now_unix_ms: i64) -> Self {
        Self {
            now: AtomicI64::new(now_unix_ms),
        }
    }

    pub fn set(&self, now_unix_ms: i64) {
        self.now.store(now_unix_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: i64) {
        self.now.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

struct Observation {
    task: tokio::task::JoinHandle<()>,
}

/// One in-flight Standalone pairing attempt.
struct PairingAttempt {
    /// Feeds the synchronous Core decision callback. `None` once answered.
    decision: Option<mpsc::UnboundedSender<PairingDecision>>,
    /// True once an approval was handed to Core. The backend may already be
    /// committing the device grant; cancelling now would abort an in-flight
    /// commit and publish a false `cancelled` outcome, so `PairingCancel` is
    /// refused until `finish_pairing` publishes the real result.
    approved: bool,
    task: tokio::task::JoinHandle<()>,
}

/// Generation-fenced pairing runtime shared by every controller clone.
#[derive(Default)]
struct PairingRuntime {
    generation: u64,
    attempt: Option<PairingAttempt>,
}

/// Generation-fenced cold-start orchestration.
///
/// One `Bootstrap` owns at most one control-plane branch (authoritative shell
/// read plus Cloud directory) and one data-plane branch (Host monitor plus the
/// first session page). A second `Bootstrap` advances the generation and aborts
/// both, so two concurrent dispatches cannot both commit a cache-first
/// projection, and the shell fence (`ShellStore::begin_load`) is always owned by
/// the newest control branch.
#[derive(Default)]
struct BootstrapRuntime {
    generation: u64,
    control: Option<tokio::task::JoinHandle<()>>,
    data: Option<tokio::task::JoinHandle<()>>,
    /// Host whose data-plane branch (monitor + first page) is in flight, so a
    /// foreground `Resume` can skip duplicating exactly that work.
    data_host: Option<String>,
}

/// Generation-fenced foreground resume refresh.
#[derive(Default)]
struct ResumeRuntime {
    generation: u64,
    task: Option<tokio::task::JoinHandle<()>>,
    /// Deduped foreground reconnect task spawned while Bootstrap owns the monitor.
    dedupe_task: Option<tokio::task::JoinHandle<()>>,
    /// Host the in-flight resume refresh owns.
    host: Option<String>,
}

/// Backoff state for one Host whose watch keeps ending without an error.
#[derive(Default)]
struct WatchRetryState {
    attempts: u32,
    last_attempt: Option<tokio::time::Instant>,
}

/// Single-flight session list reconciler state shared across monitor events.
#[derive(Default)]
struct SessionListReconcile {
    in_flight_host: Option<String>,
    dirty_host: Option<String>,
    task: Option<tokio::task::JoinHandle<()>>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForgetMode {
    Device,
    LocalOnly,
}

/// Hierarchical cancellation scopes owned by the controller.
///
/// Cancelling `identity` cascades to every child token derived from it
/// (for example in-flight attachment downloads) and replaces the root with a
/// fresh token for the next signed-in identity.
struct ScopeTokens {
    identity: CancellationToken,
}

impl Default for ScopeTokens {
    fn default() -> Self {
        Self {
            identity: CancellationToken::new(),
        }
    }
}

impl ScopeTokens {
    fn identity_child(&self) -> CancellationToken {
        self.identity.child_token()
    }

    fn reset_identity(&mut self) {
        self.identity.cancel();
        self.identity = CancellationToken::new();
    }
}

/// State shared by every clone of the controller handle.
/// The desired persisted state of one session's composer draft after a draft
/// mutation. A newer target supersedes every older one for that session.
#[derive(Clone, Debug, PartialEq, Eq)]
enum DraftPersistTarget {
    /// Persist one coherent text + attachment-metadata document.
    Document(crate::app_state::backend::DraftDocument),
    /// Remove the draft rows entirely (explicit clear with no attachments, or a
    /// sent message moving its text and chips into the outbox).
    Clear,
    /// A `ClearDraft` that arrived after the conversation closed: clear only
    /// the text row while preserving whatever attachment metadata is on disk.
    ClearTextPreservingAttachments,
    /// A `SaveDraft` for a session that is not open in this controller and has
    /// no recorded document to build on: replace only the persisted text while
    /// preserving the attachment metadata already stored on disk.
    TextPreservingAttachments(String),
}

/// Latest draft write intent for one session.
#[derive(Clone)]
struct DraftWriteState {
    /// Monotone revision of the latest accepted in-memory/persisted intent.
    revision: u64,
    latest: DraftPersistTarget,
}

struct HostMonitorHandle {
    hosts: Vec<String>,
    task: tokio::task::JoinHandle<()>,
}

impl HostMonitorHandle {
    #[cfg(test)]
    fn is_finished(&self) -> bool {
        self.task.is_finished()
    }
}

struct Shared {
    backend: Arc<dyn CoreBackend>,
    state: Mutex<AppState>,
    hub: ObserverHub,
    clock: Arc<dyn Clock>,
    scopes: Mutex<ScopeTokens>,
    observation: Mutex<Option<Observation>>,
    /// Serializes the "check generation, then register the backend
    /// observation" step so a stale open cannot take the slot from a newer
    /// reconnect after its own check passed.
    observation_start: tokio::sync::Mutex<()>,
    host_monitor: Mutex<Option<HostMonitorHandle>>,
    session_list_reconcile: Mutex<SessionListReconcile>,
    pairing: Mutex<PairingRuntime>,
    bootstrap: Mutex<BootstrapRuntime>,
    resume: Mutex<ResumeRuntime>,
    /// Exponential backoff state for bare watch-end retries, per Host.
    watch_retries: Mutex<HashMap<String, WatchRetryState>>,
    /// Pending delayed retry task after a recoverable bare watch end.
    watch_retry_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Dedupes the one background shell refresh a terminal Host authority loss
    /// schedules. Op-fenced like every other load; never runs under the state
    /// lock.
    authority_refresh: Mutex<Option<tokio::task::JoinHandle<()>>>,
    /// Serializes last-known session-model writes so an older accepted read
    /// cannot land in storage after a newer selection or model read.
    session_model_persist: tokio::sync::Mutex<()>,
    downloads: Mutex<HashMap<(SessionRef, String), Cancellation>>,
    /// One-shot guard for hydrating the persistent attachment cache. Loading is
    /// deferred to the first bootstrap/open so constructing a controller never
    /// touches the cache database or the profile lock.
    attachments_restored: std::sync::atomic::AtomicBool,
    /// Wakes `AttachmentTransfer` waiters on every transfer transition.
    attachment_changed: tokio::sync::Notify,
    /// Monotonic identity of the newest composer text/caret update started by
    /// the shell. A dispatch awaits Host capability/search reads before it can
    /// project the draft, so an older keystroke must not apply over a newer one.
    composer_input_seq: std::sync::atomic::AtomicU64,
    /// Monotonic identity of the newest remote-browser search query so rapid
    /// keystrokes debounce cleanly without sending redundant Host RPCs.
    remote_browser_search_seq: std::sync::atomic::AtomicU64,
    /// Short-TTL in-memory SWR cache of root `@` completion results keyed by
    /// `(host_id, workspace_root)`. Cleared on identity reset or Host removal.
    at_completion_cache: Mutex<HashMap<(String, String), CachedAtCompletion>>,
    /// Per-session monotone draft revision + latest desired persisted target.
    /// Composer saves, clears, attachment edits, completion refs, sends and
    /// restores all record under the state lock so revision order matches the
    /// in-memory draft order; the writer below skips stale targets and repairs
    /// any write that a newer revision superseded while it was in flight.
    draft_writes: Mutex<HashMap<String, DraftWriteState>>,
    wait_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    scenario: Option<String>,
}

#[derive(Clone)]
pub(super) struct CachedAtCompletion {
    pub(super) items: Vec<crate::app_state::snapshot::AppCompletionItem>,
    pub(super) fetched_at: std::time::Instant,
}

impl Drop for Shared {
    fn drop(&mut self) {
        self.reset_identity_scope();
        if let Some(task) = self.wait_task.lock().expect("wait task").take() {
            task.abort();
        }
    }
}

/// Base delay before the retry after a recoverable watch end.
const WATCH_RETRY_BASE: Duration = Duration::from_millis(500);
/// Cap for the exponential watch-end retry backoff.
const WATCH_RETRY_CAP: Duration = Duration::from_secs(8);
/// Attempts after which a flapping watch stops auto-retrying. The conversation
/// stays recoverable; a connection transition, monitor restart, foreground
/// resume or network restore resets the count and retries again.
const WATCH_RETRY_MAX_ATTEMPTS: u32 = 5;
/// A watch that stayed live this long starts the backoff from the base again.
const WATCH_RETRY_RESET_AFTER: Duration = Duration::from_secs(30);

const SCOPES: [StoreScope; 7] = [
    StoreScope::Shell,
    StoreScope::SessionList,
    StoreScope::Conversation,
    StoreScope::SessionManagement,
    StoreScope::Attachments,
    StoreScope::Diagnostics,
    StoreScope::RemoteBrowser,
];

impl Shared {
    /// Record the newest desired persisted draft target for `session`.
    ///
    /// Callers that also mutate in-memory draft state must call this while
    /// holding `self.state` so the revision order matches the in-memory order;
    /// `draft_writes` is always taken after `state`, never before.
    fn record_draft_change_locked(&self, session: &SessionRef, target: DraftPersistTarget) -> u64 {
        let key = format!("{}/{}", session.host_id, session.session_id);
        let mut writes = self.draft_writes.lock().expect("draft writes");
        let state = writes.entry(key).or_insert_with(|| DraftWriteState {
            revision: 0,
            latest: target.clone(),
        });
        state.revision = state.revision.wrapping_add(1);
        state.latest = target;
        state.revision
    }

    /// Latest recorded target and its revision for `session`.
    fn latest_draft_write(&self, session: &SessionRef) -> Option<(u64, DraftPersistTarget)> {
        let key = format!("{}/{}", session.host_id, session.session_id);
        self.draft_writes
            .lock()
            .expect("draft writes")
            .get(&key)
            .map(|state| (state.revision, state.latest.clone()))
    }

    fn mutate<T>(&self, change: impl FnOnce(&mut AppState) -> T) -> (T, Vec<StoreSnapshot>) {
        let mut state = self.state.lock().expect("app state");
        let before: Vec<u64> = SCOPES
            .iter()
            .map(|scope| crate::app_state::stores::revision_of(&state, *scope))
            .collect();
        let hosts_before = state.shell.host_ids();
        let cloud_only_before = state.shell.cloud_only_host_ids();
        let cloud_generation_before = state.shell.cloud_account_generation();
        let open_conversation_host_before = state
            .conversation
            .session()
            .map(|session| session.host_id.clone());
        let value = change(&mut state);
        let mut removed_hosts: Vec<String> = hosts_before
            .into_iter()
            .filter(|host_id| !state.shell.has_host(host_id))
            .collect();
        if state.shell.cloud_account_generation() != cloud_generation_before {
            // An account switch can retain the same Host id under a new
            // account; its sibling-store projections still belong to the old
            // account, so clear prior Cloud-only hosts even when they remain.
            removed_hosts.extend(cloud_only_before);
            removed_hosts.sort();
            removed_hosts.dedup();
        }
        // Clearing sibling projections is part of the same state transition:
        // snapshot revisions are compared after the Host reconciliation is
        // applied. This is the single Host-removal reconcile point.
        let dropped_host_uploads = state.clear_hosts_from_stores(&removed_hosts);
        let conversation_closed_by_host_removal = open_conversation_host_before
            .as_ref()
            .is_some_and(|host_id| removed_hosts.contains(host_id))
            && state.conversation.session().is_none();
        // Active in-flight outbox sends keep their session's running status
        // visible in the session list even after closing the conversation page.
        state.reconcile_outbox_projections();
        // Policy A is reconciled once per transition, after every store has
        // applied its change, so the shell landing projection carries the same
        // session list state the shell will render.
        state.reconcile_landing();
        // The session-list connection badge joins the shell's Host monitor with
        // the list's inventory state; reconcile it at the same single point.
        state.reconcile_session_list_connection();
        // Page snapshots stay self-sufficient: the timeline and details pages
        // project the display fields they used to join from sibling stores.
        state.reconcile_conversation_display();
        // Verified attachment copies are joined from the attachment store, so
        // a relaunch or history refresh shows a cached image on the first frame
        // instead of re-downloading it.
        state.reconcile_attachment_hydration();
        state.reconcile_inspection_display();
        // The activity projection is derived state rather than a seventh store.
        // Reconcile it before the revision comparison so a phase transition
        // publishes the conversation (and a new alert publishes the shell) in
        // the same commit that caused it.
        let now_unix_ms = self.clock.now_unix_ms();
        state.reconcile_activity(now_unix_ms);
        let mut snapshots = Vec::new();
        for (index, scope) in SCOPES.iter().enumerate() {
            if crate::app_state::stores::revision_of(&state, *scope) != before[index] {
                snapshots.push(state.snapshot(*scope));
            }
        }
        drop(state);
        if !dropped_host_uploads.is_empty() {
            conversation::delete_staged_uploads(&dropped_host_uploads);
        }
        if !removed_hosts.is_empty() {
            self.remote_browser_search_seq
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.evict_at_completion_cache_for_hosts(&removed_hosts);
            if conversation_closed_by_host_removal {
                self.stop_observation();
            }
            self.stop_host_monitor_for_hosts(&removed_hosts);
            self.cancel_downloads_for_hosts(&removed_hosts);
            // The Host's cached attachment files live outside the cache
            // database, so the row deletion done inside the state transition is
            // paired with an explicit file sweep here.
            let _ = self
                .backend
                .clear_cached_attachments_for_hosts(&removed_hosts);
        }
        (value, snapshots)
    }

    fn evict_at_completion_cache_for_hosts(&self, removed_hosts: &[String]) {
        self.at_completion_cache
            .lock()
            .expect("at completion cache")
            .retain(|(host_id, _), _| !removed_hosts.contains(host_id));
    }

    fn stop_host_monitor_for_hosts(&self, removed_hosts: &[String]) {
        let mut slot = self.host_monitor.lock().expect("host monitor");
        if let Some(handle) = slot.as_mut() {
            handle
                .hosts
                .retain(|host_id| !removed_hosts.contains(host_id));
            if handle.hosts.is_empty() {
                if let Some(handle) = slot.take() {
                    handle.task.abort();
                }
            }
        }
    }

    /// A Host removed by any state transition no longer owns in-flight
    /// attachment downloads, whether the removal came from a Shell refresh or
    /// a Cloud account mutation.
    fn cancel_downloads_for_hosts(&self, removed_hosts: &[String]) {
        let active: Vec<Cancellation> = {
            let mut downloads = self.downloads.lock().expect("download lock");
            let keys: Vec<(SessionRef, String)> = downloads
                .keys()
                .filter(|(session, _)| removed_hosts.contains(&session.host_id))
                .cloned()
                .collect();
            keys.into_iter()
                .filter_map(|key| downloads.remove(&key))
                .collect()
        };
        if active.is_empty() {
            return;
        }
        for cancellation in &active {
            cancellation.cancel();
        }
    }

    fn publish(&self, snapshots: Vec<StoreSnapshot>, deltas: Vec<LiveDelta>) {
        let mut events: Vec<AppEvent> = snapshots.into_iter().map(AppEvent::Snapshot).collect();
        events.extend(deltas.into_iter().map(AppEvent::Delta));
        self.hub.publish(&events);
        // State is visible before waiters resume; a Host removal or transfer
        // transition that wakes a wait must never let it observe an older
        // Attachments snapshot.
        self.attachment_changed.notify_waiters();
    }

    fn update<T>(&self, change: impl FnOnce(&mut AppState) -> T) -> T {
        let (value, snapshots) = self.mutate(change);
        self.publish(snapshots, Vec::new());
        value
    }

    pub(super) fn update_conversation(
        &self,
        generation: u64,
        session: &SessionRef,
        change: impl FnOnce(&mut crate::app_state::stores::conversation::ConversationStore),
    ) -> bool {
        self.update_conversation_inner(generation, session, true, change)
    }

    /// Apply a conversation-only update (draft/history/failed open setup) that
    /// does not yet make the conversation authoritative for the session list.
    pub(super) fn update_conversation_quiet(
        &self,
        generation: u64,
        session: &SessionRef,
        change: impl FnOnce(&mut crate::app_state::stores::conversation::ConversationStore),
    ) -> bool {
        self.update_conversation_inner(generation, session, false, change)
    }

    fn update_conversation_inner(
        &self,
        generation: u64,
        session: &SessionRef,
        sync_session_list: bool,
        change: impl FnOnce(&mut crate::app_state::stores::conversation::ConversationStore),
    ) -> bool {
        let (applied, snapshots) = self.mutate(|state| {
            if state.conversation.is_current(generation, session) {
                change(&mut state.conversation);
                if sync_session_list {
                    sync_conversation_session_list(state, session);
                }
                true
            } else {
                false
            }
        });
        if applied {
            self.publish(snapshots, Vec::new());
        }
        applied
    }

    /// Start one queue refresh for the current conversation and return its
    /// fence token. Returns `None` when the conversation is no longer current,
    /// in which case no queue read should be issued.
    fn begin_queue(
        &self,
        generation: u64,
        session: &SessionRef,
    ) -> Option<crate::app_state::stores::op_fence::OpToken> {
        let (token, snapshots) = self.mutate(|state| {
            state
                .conversation
                .is_current(generation, session)
                .then(|| state.conversation.begin_queue())
        });
        if token.is_some() {
            self.publish(snapshots, Vec::new());
        }
        token
    }

    fn apply_event(self: &Arc<Self>, generation: u64, event: SessionEvent) {
        let session = SessionRef::new(
            event.session.host_id.clone(),
            event.session.session_id.clone(),
        );
        let committed_message_at = match &event.payload {
            crate::api::SessionEventPayload::Conversation(
                crate::conversation::ViewUpdate::Message { message, .. },
            ) => Some(message.authored_at_unix_ms),
            _ => None,
        };
        let live_user_commit = match &event.payload {
            crate::api::SessionEventPayload::Conversation(
                crate::conversation::ViewUpdate::Message { message, .. },
            ) if message.role == crate::conversation::MessageRole::User => Some((
                message.delivery_id.as_deref(),
                crate::app_state::stores::conversation::message_text_block(message),
            )),
            _ => None,
        };
        let live_user_message = match &event.payload {
            crate::api::SessionEventPayload::Conversation(
                crate::conversation::ViewUpdate::Message { message, .. },
            ) if message.role == crate::conversation::MessageRole::User => Some(message.clone()),
            _ => None,
        };
        let history_messages = match &event.payload {
            crate::api::SessionEventPayload::HistorySnapshot(snapshot) => {
                Some(snapshot.page.messages.as_slice())
            }
            _ => None,
        };
        let is_committed_message = committed_message_at.is_some();
        // Only fence and start a queue refresh when there is a runtime that can
        // complete it; otherwise the queue would stay Loading forever.
        let runtime = tokio::runtime::Handle::try_current().ok();
        let (
            (
                deltas,
                queue_token,
                seen_to_persist,
                claimed_deferred_interrupt,
                outbox_save,
                sent_upload_seeds,
                retired_outbox_ids,
                retired_uploads,
            ),
            snapshots,
        ) = self.mutate(|state| {
            if !state.conversation.is_current(generation, &session) {
                // A committed user message for a switched-away conversation
                // is not applied to the UI, but it still proves an in-flight
                // send whose deferred stop was carried. Record that
                // session-scoped proof so reopening the conversation
                // dispatches the stop instead of discarding it.
                if let Some((delivery_id, text)) = live_user_commit {
                    state.conversation.mark_carried_live_commit_for_session(
                        &session,
                        Some(generation),
                        delivery_id,
                        text,
                    );
                } else if let Some(messages) = history_messages {
                    state
                        .conversation
                        .reconcile_carried_stops_with_messages(&session, messages);
                }
                return (
                    Vec::new(),
                    None,
                    None,
                    false,
                    None,
                    Vec::new(),
                    Vec::new(),
                    Vec::new(),
                );
            }
            let was_running = state.conversation.running();
            let had_queued_items = state.conversation.has_queued_items();
            let deltas = state.conversation.apply_event(&event);
            // A committed user message (live echo or history baseline) is
            // proof for any submission it identifies or matches as new: retire
            // the durable outbox row and heal the conversation lane (hydrated
            // pending bubble, failed/uncertain row, command banner) in the same
            // transition so neither a duplicate bubble nor a stale failure
            // survives.
            let mut retired_entries = Vec::new();
            if let Some(messages) = history_messages {
                retired_entries.extend(
                    state
                        .outbox
                        .retire_committed_for_session(&session, messages),
                );
            }
            if let Some(message) = live_user_message.as_ref() {
                retired_entries
                    .extend(state.outbox.retire_committed_for_message(&session, message));
            }
            if !retired_entries.is_empty() {
                let mut committed_messages: Vec<crate::conversation::ConversationMessage> =
                    Vec::new();
                if let Some(messages) = history_messages {
                    committed_messages.extend(messages.iter().cloned());
                }
                if let Some(message) = live_user_message.as_ref() {
                    committed_messages.push(message.clone());
                }
                state
                    .conversation
                    .reconcile_outbox_commits(&retired_entries, &committed_messages);
            }
            let retired_outbox_ids: Vec<String> = retired_entries
                .iter()
                .map(|retired| retired.entry.client_id.clone())
                .collect();
            let mut sent_upload_seeds = Vec::new();
            if self.backend.attachment_cache_dir().is_some()
                && state.conversation.has_pending_sent_uploads()
            {
                for delta in &deltas {
                    if let LiveDelta::MessageCommitted { item, .. } = delta {
                        if item.role == crate::app_state::snapshot::ItemRole::User {
                            for block in &item.blocks {
                                if let crate::app_state::snapshot::BlockPayload::Attachment {
                                    media_type,
                                    name,
                                    reference,
                                    cache_key,
                                    ..
                                } = &block.payload
                                {
                                    if let Some(upload) = state
                                        .conversation
                                        .take_matching_sent_upload(name, media_type)
                                    {
                                        sent_upload_seeds.push((
                                            upload,
                                            cache_key.clone(),
                                            reference.clone(),
                                            media_type.clone(),
                                        ));
                                    }
                                }
                            }
                        }
                    }
                }
                if let Some(messages) = history_messages {
                    // Only the committed messages that actually proved retired
                    // entries may consume their staged uploads. An unrelated
                    // older attachment in the baseline must not seed the wrong
                    // cache key or delete the new send's only local bytes.
                    if !retired_entries.is_empty() {
                        sent_upload_seeds.extend(
                            state
                                .conversation
                                .take_sent_upload_seeds_for_retired(&retired_entries, messages),
                        );
                    }
                }
            }
            // Staging files of retired entries that seeding did not consume
            // and that no surviving entry references are released after the
            // transition. Seeded uploads are deleted by the seed helper only
            // after their bytes are committed into Core's attachment cache.
            let seeded_paths: std::collections::HashSet<&str> = sent_upload_seeds
                .iter()
                .map(|(upload, _, _, _)| upload.staging_path.as_str())
                .collect();
            let mut retired_uploads = Vec::new();
            for retired in &retired_entries {
                for upload in &retired.entry.attachments.local_uploads {
                    if seeded_paths.contains(upload.staging_path.as_str()) {
                        continue;
                    }
                    if state.outbox.references_staging_path(&upload.staging_path) {
                        continue;
                    }
                    retired_uploads.push(upload.clone());
                }
            }
            let (now_running, _, _) = state.conversation.live_session_status();
            sync_conversation_session_list(state, &session);
            let seen_to_persist = committed_message_at.filter(|&ts| ts > 0);
            if let Some(seen_at) = seen_to_persist {
                state
                    .session_list
                    .mark_seen(&session.host_id, &session.session_id, seen_at);
            }
            let can_read_queue = state
                .conversation
                .capabilities()
                .is_none_or(|caps| caps.pending_queue_read);
            let refresh_queue = can_read_queue
                && ((now_running && !was_running)
                    || (had_queued_items && (!now_running || is_committed_message)));
            let queue_token =
                (refresh_queue && runtime.is_some()).then(|| state.conversation.begin_queue());
            // A live commit can be the proof that arms a deferred stop;
            // only claim it when there is a runtime to dispatch the RPC,
            // otherwise `interrupting` would stay stuck true forever.
            // A reopened conversation has no transient send row, so a live
            // commit that proves a carried stop dispatches it here instead
            // of waiting for a command lane that may never settle.
            let mut outbox_save = None;
            let claimed_deferred_interrupt = if runtime.is_some() {
                if state.conversation.claim_deferred_interrupt() {
                    true
                } else if let Some(client_id) = state
                    .conversation
                    .claim_live_committed_carried_stop_for_current()
                {
                    // The carried stop is now dispatched from this live-commit
                    // proof; consume and persist the durable outbox arm in the
                    // same transition so the later accepted receipt cannot
                    // claim and dispatch the interrupt a second time.
                    state.outbox.claim_interrupt(&client_id);
                    outbox_save = state.outbox.entry_clone(&client_id);
                    true
                } else {
                    false
                }
            } else {
                false
            };
            (
                deltas,
                queue_token,
                seen_to_persist,
                claimed_deferred_interrupt,
                outbox_save,
                sent_upload_seeds,
                retired_outbox_ids,
                retired_uploads,
            )
        });
        self.publish(snapshots, deltas);
        if let Some(entry) = outbox_save {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let shared = Arc::clone(self);
                handle.spawn(async move {
                    let _ = shared.backend.save_outbox_entry(&entry).await;
                });
            }
        }
        if !retired_outbox_ids.is_empty() {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let shared = Arc::clone(self);
                handle.spawn(async move {
                    for client_id in retired_outbox_ids {
                        let _ = shared.backend.delete_outbox_entry(&client_id).await;
                    }
                });
            }
        }
        if !sent_upload_seeds.is_empty() {
            self.seed_sent_uploads_into_attachment_cache(&session, sent_upload_seeds);
        }
        conversation::delete_staged_uploads(&retired_uploads);
        if let Some(seen_at) = seen_to_persist {
            if let Ok(handle) = tokio::runtime::Handle::try_current() {
                let shared = Arc::clone(self);
                let key = session.key();
                handle.spawn(async move {
                    let _ = shared.backend.mark_session_seen(&key, seen_at).await;
                });
            }
        }
        let deferred_session = claimed_deferred_interrupt.then(|| session.clone());
        if let (Some(token), Some(handle)) = (queue_token, runtime.as_ref()) {
            let shared = Arc::clone(self);
            handle.spawn(async move {
                match shared.backend.load_queue(&session.key()).await {
                    Ok(queue) => {
                        shared.update_conversation(generation, &session, |conv| {
                            conv.apply_queue(token, &queue);
                        });
                    }
                    Err(error) => {
                        let error = AppError::from(error);
                        shared.update_conversation(generation, &session, |conv| {
                            conv.fail_queue(token, error.clone());
                        });
                    }
                }
            });
        }
        // A live commit can be the first proof that an accepted submission was
        // delivered. The claim above consumed any deferred stop atomically, so
        // this RPC targets the owning conversation and no other proof path can
        // dispatch a second one.
        if let (Some(deferred_session), Some(handle)) = (deferred_session, runtime) {
            let controller = AppController {
                shared: Arc::clone(self),
            };
            handle.spawn(async move {
                let _ = controller
                    .dispatch_deferred_interrupt(&deferred_session, generation)
                    .await;
            });
        }
    }

    /// Delay before the next retry for this Host, or `None` once the capped
    /// attempt budget for one flapping episode is spent.
    ///
    /// Attempts double from the base up to the cap. A watch that stayed live
    /// longer than [`WATCH_RETRY_RESET_AFTER`] starts the episode fresh.
    fn next_watch_retry_delay(&self, host_id: &str) -> Option<Duration> {
        let now = tokio::time::Instant::now();
        let mut retries = self.watch_retries.lock().expect("watch retries");
        if retries
            .get(host_id)
            .and_then(|state| state.last_attempt)
            .is_some_and(|last| now.duration_since(last) >= WATCH_RETRY_RESET_AFTER)
        {
            retries.remove(host_id);
        }
        let state = retries.entry(host_id.to_owned()).or_default();
        if state.attempts >= WATCH_RETRY_MAX_ATTEMPTS {
            return None;
        }
        state.attempts += 1;
        state.last_attempt = Some(now);
        let shift = (state.attempts - 1).min(10);
        Some(
            WATCH_RETRY_BASE
                .saturating_mul(1u32 << shift)
                .min(WATCH_RETRY_CAP),
        )
    }

    /// Abort any pending delayed watch-end retry task.
    fn abort_watch_retry_task(&self) {
        if let Some(task) = self
            .watch_retry_task
            .lock()
            .expect("watch retry task")
            .take()
        {
            task.abort();
        }
    }

    /// Clear the flapping-watch backoff after a deliberate recovery signal.
    fn reset_watch_retry(&self, host_id: &str) {
        self.abort_watch_retry_task();
        self.watch_retries
            .lock()
            .expect("watch retries")
            .remove(host_id);
    }

    fn end_watch(self: &Arc<Self>, generation: u64, session: &SessionRef) {
        let (changed, snapshots) = self.mutate(|state| {
            if state.conversation.is_current(generation, session) {
                state.conversation.watch_ended();
                true
            } else {
                false
            }
        });
        if changed {
            self.publish(
                snapshots,
                vec![LiveDelta::PreviewCleared {
                    session: session.clone(),
                }],
            );
            // A recoverable watch loss can end while the Host still reports
            // Connected, so no connection transition will retrigger the
            // reattach. Retry once in the background with capped exponential
            // backoff: a retry whose watch ends again schedules exactly one
            // more attempt, so a Host that keeps closing its watch cannot spin
            // forever at a fixed interval.
            let host_id = session.host_id.clone();
            let recoverable = {
                let state = self.state.lock().expect("app state");
                state.conversation.needs_auto_reconnect(&host_id)
            };
            if recoverable {
                if let Some(delay) = self.next_watch_retry_delay(&host_id) {
                    let weak = Arc::downgrade(self);
                    let task = tokio::spawn(async move {
                        tokio::time::sleep(delay).await;
                        if let Some(shared) = weak.upgrade() {
                            conversation::schedule_conversation_auto_reconnect(shared, host_id);
                        }
                    });
                    if let Some(previous) = self
                        .watch_retry_task
                        .lock()
                        .expect("watch retry task")
                        .replace(task)
                    {
                        previous.abort();
                    }
                }
            }
        }
    }

    fn identity_child_token(&self) -> CancellationToken {
        self.scopes.lock().expect("scope tokens").identity_child()
    }

    /// Capture a result token scoped to the current identity only.
    fn identity_scope(&self) -> ScopeToken {
        let state = self.state.lock().expect("app state");
        state.identity_scope()
    }

    /// Capture a result token scoped to the current identity and Cloud account.
    fn host_scope(&self) -> ScopeToken {
        let state = self.state.lock().expect("app state");
        state.scope(AccountScope::Same)
    }

    /// True when `token` is still accepted by the current identity and account.
    fn scope_accepts(&self, token: &ScopeToken) -> bool {
        let state = self.state.lock().expect("app state");
        state.scope_accepts(token)
    }

    /// Apply one asynchronous result after validating its scope token.
    ///
    /// This is the single commit entry point for scoped results: a result
    /// started before an identity reset or a Cloud account change is dropped
    /// without mutating a store or publishing a snapshot.
    fn commit<T>(&self, token: &ScopeToken, change: impl FnOnce(&mut AppState) -> T) -> Option<T> {
        let (value, snapshots) = self.mutate(|state| {
            if !state.scope_accepts(token) {
                return None;
            }
            Some(change(state))
        });
        if value.is_some() {
            self.publish(snapshots, Vec::new());
        }
        value
    }

    /// Cancel every identity-scoped background task (observation, host
    /// monitor, pairing, and in-flight attachment downloads) and mint a fresh
    /// identity cancellation scope.
    fn reset_identity_scope(&self) {
        self.scopes.lock().expect("scope tokens").reset_identity();
        self.at_completion_cache
            .lock()
            .expect("at completion cache")
            .clear();
        self.draft_writes.lock().expect("draft writes").clear();
        self.abort_pairing();
        self.abort_bootstrap();
        self.abort_resume();
        self.abort_watch_retry_task();
        self.stop_observation();
        self.stop_host_monitor_task();
        self.abort_session_list_reconcile();
        let active: Vec<((SessionRef, String), Cancellation)> = self
            .downloads
            .lock()
            .expect("download lock")
            .drain()
            .collect();
        if !active.is_empty() {
            for (_, cancellation) in &active {
                cancellation.cancel();
            }
            self.update(|state| {
                for ((session, attachment_ref), _) in &active {
                    state.attachments.cancel(session, attachment_ref);
                }
            });
            self.attachment_changed.notify_waiters();
        }
    }

    fn stop_host_monitor_task(&self) {
        if let Some(handle) = self.host_monitor.lock().expect("host monitor").take() {
            handle.task.abort();
        }
    }

    fn host_monitor_running_for(&self, host_id: &str) -> bool {
        let guard = self.host_monitor.lock().expect("host monitor");
        guard.as_ref().is_some_and(|handle| {
            !handle.task.is_finished() && handle.hosts.iter().any(|host| host == host_id)
        })
    }

    /// Drop any in-flight single-flight session-list reconcile and its fence
    /// bookkeeping. Only an identity reset or shutdown may cancel the load: a
    /// monitor restart or stop must let an already-started page load settle,
    /// otherwise the store would stay `Loading` with no owner to apply or fail
    /// its token.
    fn abort_session_list_reconcile(&self) {
        let mut reconcile = self
            .session_list_reconcile
            .lock()
            .expect("session list reconcile");
        reconcile.in_flight_host = None;
        reconcile.dirty_host = None;
        if let Some(task) = reconcile.task.take() {
            task.abort();
        }
    }

    fn stop_observation(&self) {
        self.abort_watch_retry_task();
        let mut observation = self.observation.lock().expect("observation lock");
        if let Some(observation) = observation.take() {
            observation.task.abort();
        }
    }

    /// Supersede any in-flight Bootstrap and abort both of its branches.
    ///
    /// Returns the new generation. The caller spawns branches that commit only
    /// while [`Shared::bootstrap_is_current`] still holds for this generation,
    /// so a superseded cold start abandons cleanly instead of racing the newer
    /// one for the shell projection.
    fn begin_bootstrap(&self) -> u64 {
        let mut runtime = self.bootstrap.lock().expect("bootstrap");
        runtime.generation = runtime.generation.wrapping_add(1);
        if let Some(task) = runtime.control.take() {
            task.abort();
        }
        if let Some(task) = runtime.data.take() {
            task.abort();
        }
        runtime.data_host = None;
        runtime.generation
    }

    fn bootstrap_is_current(&self, generation: u64) -> bool {
        self.bootstrap.lock().expect("bootstrap").generation == generation
    }

    /// Register one Bootstrap branch handle, aborting it when the generation
    /// was superseded while the branch was being spawned.
    fn register_bootstrap_branch(
        &self,
        generation: u64,
        task: tokio::task::JoinHandle<()>,
        data: bool,
        host: Option<String>,
    ) {
        let mut runtime = self.bootstrap.lock().expect("bootstrap");
        if runtime.generation != generation {
            drop(runtime);
            task.abort();
            return;
        }
        if data {
            runtime.data = Some(task);
            runtime.data_host = host;
        } else {
            runtime.control = Some(task);
        }
    }

    /// True while this Host's Bootstrap data-plane branch (monitor + first page)
    /// is still running.
    fn bootstrap_data_in_flight(&self, host_id: &str) -> bool {
        let runtime = self.bootstrap.lock().expect("bootstrap");
        runtime.data_host.as_deref() == Some(host_id)
            && runtime
                .data
                .as_ref()
                .is_some_and(|task| !task.is_finished())
    }

    /// True while this Host's foreground Resume branch is still running.
    fn resume_in_flight(&self, host_id: &str) -> bool {
        let runtime = self.resume.lock().expect("resume");
        runtime.host.as_deref() == Some(host_id)
            && runtime
                .task
                .as_ref()
                .is_some_and(|task| !task.is_finished())
    }

    /// Abandon every Bootstrap branch. Only shutdown and identity resets may do
    /// this: a superseding Bootstrap owns the shell fence it takes over.
    fn abort_bootstrap(&self) {
        let mut runtime = self.bootstrap.lock().expect("bootstrap");
        runtime.generation = runtime.generation.wrapping_add(1);
        if let Some(task) = runtime.control.take() {
            task.abort();
        }
        if let Some(task) = runtime.data.take() {
            task.abort();
        }
        runtime.data_host = None;
    }

    /// Supersede any in-flight foreground resume refresh.
    fn begin_resume(&self) -> u64 {
        let mut runtime = self.resume.lock().expect("resume");
        runtime.generation = runtime.generation.wrapping_add(1);
        if let Some(task) = runtime.task.take() {
            task.abort();
        }
        runtime.host = None;
        runtime.generation
    }

    fn resume_is_current(&self, generation: u64) -> bool {
        self.resume.lock().expect("resume").generation == generation
    }

    fn register_resume(&self, generation: u64, task: tokio::task::JoinHandle<()>, host: String) {
        let mut runtime = self.resume.lock().expect("resume");
        if runtime.generation != generation {
            drop(runtime);
            task.abort();
            return;
        }
        runtime.task = Some(task);
        runtime.host = Some(host);
    }

    fn set_resume_dedupe_task(&self, task: tokio::task::JoinHandle<()>) {
        let mut runtime = self.resume.lock().expect("resume");
        if let Some(previous) = runtime.dedupe_task.replace(task) {
            previous.abort();
        }
    }

    fn abort_resume(&self) {
        let mut runtime = self.resume.lock().expect("resume");
        runtime.generation = runtime.generation.wrapping_add(1);
        if let Some(task) = runtime.task.take() {
            task.abort();
        }
        if let Some(task) = runtime.dedupe_task.take() {
            task.abort();
        }
        runtime.host = None;
    }

    /// Record an access/auth outcome produced by a background Bootstrap or
    /// Resume branch, which dispatch's `record_access_failure` never sees.
    ///
    /// A revoked device grant becomes [`AccessState::Revoked`] immediately. On
    /// the Bootstrap path the Cloud directory read is the authoritative
    /// revocation signal (the shell read deliberately skips `/client/me`), so
    /// its `AuthenticationRequired` / `AuthorizationExpired` result signs the
    /// shell out right away instead of waiting for the next foreground action.
    ///
    /// The transition is committed through `token`, captured when the branch
    /// started, so a stale background result can never end a newer account's
    /// session or overwrite a newer identity's access state.
    fn apply_background_access_failure(&self, token: &ScopeToken, error: &AppError) {
        match error.code {
            ErrorCode::Revoked => {
                self.commit(token, |state| {
                    state.shell.record_access_failure(AccessState::Revoked);
                });
            }
            ErrorCode::ProtocolIncompatible => {
                self.commit(token, |state| {
                    state
                        .shell
                        .record_access_failure(AccessState::UpgradeRequired(error.clone()));
                });
            }
            ErrorCode::AuthenticationRequired | ErrorCode::AuthorizationExpired => {
                self.commit(token, |state| {
                    state.mutate_cloud(|cloud| cloud.signed_out(false));
                    state.shell.clear_non_local_connections();
                });
            }
            _ => {}
        }
    }

    /// Abandon the attempt without publishing a result. Used by shutdown and by
    /// identity resets, whose own transition publishes the next snapshot.
    fn abort_pairing(&self) {
        let mut runtime = self.pairing.lock().expect("pairing");
        runtime.generation += 1;
        if let Some(attempt) = runtime.attempt.take() {
            if let Some(decision) = attempt.decision {
                let _ = decision.send(PairingDecision::reject());
            }
            attempt.task.abort();
        }
    }

    /// Publish one confirmed prompt while its attempt generation is current.
    fn apply_pairing_prompt(
        &self,
        generation: u64,
        prompt: PairingPrompt,
        expires_at_unix_ms: i64,
    ) {
        let runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation {
            return;
        }
        self.update(|state| {
            state
                .shell
                .apply_pairing_prompt(crate::app_state::snapshot::AppPairingPrompt {
                    host_id: prompt.host_id,
                    access_url: prompt.access_url,
                    fingerprint: prompt.fingerprint,
                    fingerprint_display: prompt.fingerprint_display,
                    display_name: prompt.display_name,
                    os_family: prompt.os_family,
                    expires_at_unix_ms,
                })
        });
    }

    /// Send one rejection to a prompt that is still waiting for a decision.
    fn reject_pairing_decision(&self, generation: u64) -> bool {
        let mut runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation {
            return false;
        }
        let Some(attempt) = runtime.attempt.as_mut() else {
            return false;
        };
        match attempt.decision.take() {
            Some(decision) => {
                let _ = decision.send(PairingDecision::reject());
                true
            }
            None => false,
        }
    }

    /// Settle the attempt and publish its terminal outcome.
    fn finish_pairing(&self, generation: u64, timed_out: bool, result: CoreResult<PairingOutcome>) {
        let mut runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation || runtime.attempt.take().is_none() {
            return;
        }
        runtime.generation += 1;
        let outcome = match result {
            Ok(outcome) => crate::app_state::snapshot::AppPairingOutcome {
                host_id: Some(outcome.host_id),
                code: None,
                failure: None,
            },
            Err(error) => {
                let code = if timed_out {
                    ErrorCode::Timeout.as_str().to_owned()
                } else {
                    error.code().to_owned()
                };
                let failure = if timed_out {
                    crate::app_state::snapshot::PairingFailure::Timeout
                } else {
                    pairing_failure(&error)
                };
                crate::app_state::snapshot::AppPairingOutcome {
                    host_id: None,
                    code: Some(code),
                    failure: Some(failure),
                }
            }
        };
        self.update(|state| state.shell.finish_pairing(outcome));
    }
}

/// Classify one backend pairing failure into the shell's typed vocabulary.
///
/// [`ErrorCode`] folds the two security variants pairing can produce into
/// `Conflict`/`Internal`, so the Core error variant is inspected first; every
/// remaining case goes through the total [`PairingFailure::from_error_code`]
/// map.
fn pairing_failure(error: &crate::api::CoreError) -> crate::app_state::snapshot::PairingFailure {
    use crate::app_state::snapshot::PairingFailure;
    match error {
        crate::api::CoreError::FingerprintMismatch { .. } | crate::api::CoreError::Security(_) => {
            PairingFailure::FingerprintMismatch
        }
        other => PairingFailure::from_error_code(ErrorCode::from_wire(other.code())),
    }
}

/// Handle to the cross-platform application state machine.
#[derive(Clone)]
pub struct AppController {
    shared: Arc<Shared>,
}

impl AppController {
    /// Construct a controller over one backend.
    pub fn new(backend: Arc<dyn CoreBackend>) -> Self {
        Self::with_parts(backend, Arc::new(SystemClock), None)
    }

    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self {
        Self {
            shared: Arc::new(Shared {
                backend: Arc::clone(&self.shared.backend),
                state: Mutex::new(AppState::default()),
                hub: ObserverHub::new(),
                clock,
                scopes: Mutex::new(ScopeTokens::default()),
                observation: Mutex::new(None),
                observation_start: tokio::sync::Mutex::new(()),
                host_monitor: Mutex::new(None),
                session_list_reconcile: Mutex::new(SessionListReconcile::default()),
                pairing: Mutex::new(PairingRuntime::default()),
                bootstrap: Mutex::new(BootstrapRuntime::default()),
                resume: Mutex::new(ResumeRuntime::default()),
                watch_retries: Mutex::new(HashMap::new()),
                watch_retry_task: Mutex::new(None),
                authority_refresh: Mutex::new(None),
                session_model_persist: tokio::sync::Mutex::new(()),
                downloads: Mutex::new(HashMap::new()),
                attachments_restored: std::sync::atomic::AtomicBool::new(false),
                attachment_changed: tokio::sync::Notify::new(),
                composer_input_seq: std::sync::atomic::AtomicU64::new(0),
                remote_browser_search_seq: std::sync::atomic::AtomicU64::new(0),
                at_completion_cache: Mutex::new(HashMap::new()),
                draft_writes: Mutex::new(HashMap::new()),
                wait_task: Mutex::new(None),
                scenario: self.shared.scenario.clone(),
            }),
        }
    }

    pub(crate) fn with_parts(
        backend: Arc<dyn CoreBackend>,
        clock: Arc<dyn Clock>,
        scenario: Option<String>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                backend,
                state: Mutex::new(AppState::default()),
                hub: ObserverHub::new(),
                clock,
                scopes: Mutex::new(ScopeTokens::default()),
                observation: Mutex::new(None),
                observation_start: tokio::sync::Mutex::new(()),
                host_monitor: Mutex::new(None),
                session_list_reconcile: Mutex::new(SessionListReconcile::default()),
                pairing: Mutex::new(PairingRuntime::default()),
                bootstrap: Mutex::new(BootstrapRuntime::default()),
                resume: Mutex::new(ResumeRuntime::default()),
                watch_retries: Mutex::new(HashMap::new()),
                watch_retry_task: Mutex::new(None),
                authority_refresh: Mutex::new(None),
                session_model_persist: tokio::sync::Mutex::new(()),
                downloads: Mutex::new(HashMap::new()),
                attachments_restored: std::sync::atomic::AtomicBool::new(false),
                attachment_changed: tokio::sync::Notify::new(),
                composer_input_seq: std::sync::atomic::AtomicU64::new(0),
                remote_browser_search_seq: std::sync::atomic::AtomicU64::new(0),
                at_completion_cache: Mutex::new(HashMap::new()),
                draft_writes: Mutex::new(HashMap::new()),
                wait_task: Mutex::new(None),
                scenario,
            }),
        }
    }

    /// Hydrate verified attachment copies from Core's persistent cache.
    ///
    /// A row whose file the system reclaimed was already dropped by the backend,
    /// so the shell sees a clean "not downloaded" occurrence instead of a stale
    /// path. Nothing is published: the first snapshot read projects the result.
    pub(super) fn restore_cached_attachments(&self) {
        if self
            .shared
            .attachments_restored
            .swap(true, std::sync::atomic::Ordering::SeqCst)
        {
            return;
        }
        let Ok(records) = self.shared.backend.cached_attachments() else {
            return;
        };
        if records.is_empty() {
            return;
        }
        let restored = self.shared.mutate_mut(|state| {
            let mut restored = 0usize;
            for record in records {
                let session = SessionRef::new(
                    record.session.host_id.clone(),
                    record.session.session_id.clone(),
                );
                state.attachments.remember_cached(
                    &session,
                    &record.cache_key,
                    crate::app_state::stores::attachments::CachedAttachmentCopy {
                        local_path: record.local_path,
                        media_type: record.media_type,
                        ext: record.ext,
                        bytes: record.bytes,
                        sha256: record.sha256,
                    },
                );
                restored += 1;
            }
            state.reconcile_attachment_hydration();
            restored
        });
        let _ = restored;
    }

    /// Scenario identity for `for_scenario` controllers.
    pub fn scenario_id(&self) -> Option<&str> {
        self.shared.scenario.as_deref()
    }

    /// Immutable snapshot of one store scope.
    pub fn snapshot(&self, scope: StoreScope) -> StoreSnapshot {
        let mut state = self.shared.state.lock().expect("app state");
        // A shell may read before any transition has been committed, so derive
        // the activity projection here too. Reconciling is idempotent and never
        // publishes: the next mutation compares revisions against the state this
        // read left behind.
        let now_unix_ms = self.shared.clock.now_unix_ms();
        state.reconcile_activity(now_unix_ms);
        state.snapshot(scope)
    }

    /// Register a platform observer.
    pub fn subscribe(&self, observer: Arc<dyn AppObserver>) -> SubscriptionHandle {
        self.shared.hub.register(observer)
    }

    pub fn unsubscribe(&self, handle: SubscriptionHandle) -> bool {
        self.shared.hub.unregister(handle)
    }

    /// Rust event stream carrying the same events as the observer callbacks.
    pub fn subscribe_events(&self) -> AppEventReceiver {
        self.shared.hub.subscribe()
    }

    /// Publish the current snapshot of every store that has been established.
    ///
    /// Scenario construction seeds its stores before a caller can subscribe, so
    /// the snapshots emitted during seeding have no receiver. A consumer that
    /// attaches after construction (the headless `app watch` stream) calls this
    /// once to establish its event stream from the same projection
    /// [`snapshot`](Self::snapshot) reports for each seeded scope. Later
    /// transitions continue through the normal revision-compared publish path.
    /// Returns the number of snapshots published.
    pub fn publish_current_snapshots(&self) -> usize {
        let snapshots = {
            let mut state = self.shared.state.lock().expect("app state");
            let now_unix_ms = self.shared.clock.now_unix_ms();
            state.reconcile_activity(now_unix_ms);
            SCOPES
                .iter()
                .filter(|scope| crate::app_state::stores::revision_of(&state, **scope) > 0)
                .map(|scope| state.snapshot(*scope))
                .collect::<Vec<StoreSnapshot>>()
        };
        let count = snapshots.len();
        self.shared.publish(snapshots, Vec::new());
        count
    }

    /// Apply one state transition, publishing changed store snapshots like any
    /// other transition. Reserved for scenario seeding, which runs before a
    /// subscriber exists; late subscribers replay the seeded projection with
    /// [`publish_current_snapshots`](Self::publish_current_snapshots).
    pub(crate) fn update_state(&self, change: impl FnOnce(&mut AppState)) {
        self.shared.update(change);
    }

    /// Current clock value, exposed for deterministic CLI output.
    pub fn now_unix_ms(&self) -> i64 {
        self.shared.clock.now_unix_ms()
    }

    /// Stop the active observation. Called by shells when the scene ends.
    pub fn shutdown(&self) {
        self.shared.abort_bootstrap();
        self.shared.abort_resume();
        self.shared.stop_observation();
        self.shared.stop_host_monitor_task();
        self.shared.abort_session_list_reconcile();
        self.shared.abort_pairing();
        let backend = Arc::clone(&self.shared.backend);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = backend.stop_host_monitor().await;
            });
        }
        self.cancel_wait();
    }

    async fn wait_for_quiescence(&self, timeout_ms: u64) -> AppResult<()> {
        if timeout_ms == 0 {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (session, generation) = self.session_scope()?;
        self.cancel_wait();
        self.shared
            .update_conversation(generation, &session, |conv| conv.begin_wait(None));
        let shared = Arc::clone(&self.shared);
        let key = session.key();
        let task = tokio::spawn(async move {
            let result = shared.backend.wait_for_quiescence(&key, timeout_ms).await;
            let phase = wait_phase(result);
            shared.update_conversation(generation, &session, |conv| conv.finish_wait(phase));
        });
        *self.shared.wait_task.lock().expect("wait task") = Some(task);
        Ok(())
    }

    fn cancel_wait(&self) {
        if let Some(task) = self.shared.wait_task.lock().expect("wait task").take() {
            // A completed task has already published its terminal phase. The
            // handle stays in the slot until the next wait or cancellation, so
            // aborting it here would overwrite Quiescent/TimedOut/Failed with
            // Cancelled even though there was nothing left to cancel.
            if task.is_finished() {
                return;
            }
            task.abort();
            self.shared
                .update(|state| state.conversation.finish_wait(WaitPhase::Cancelled));
        }
    }

    fn session(&self) -> AppResult<SessionRef> {
        self.session_scope().map(|(session, _)| session)
    }

    fn session_scope(&self) -> AppResult<(SessionRef, u64)> {
        let state = self.shared.state.lock().expect("app state");
        if let Ok(scoped) = SCOPED_CONVERSATION.try_with(Clone::clone) {
            return if state
                .conversation
                .is_current(scoped.generation, &scoped.session)
            {
                Ok((scoped.session, scoped.generation))
            } else {
                Err(AppError::new(ErrorCode::NotOpen))
            };
        }
        state
            .conversation
            .session()
            .cloned()
            .map(|session| (session, state.conversation.generation()))
            .ok_or_else(|| AppError::new(ErrorCode::NotOpen))
    }

    /// Capture the generation of an explicit-session result target.
    ///
    /// Under a scoped dispatch the target generation is authoritative even if
    /// the same session has since been reopened. An unscoped dispatch only
    /// captures the generation when that session is actually open.
    fn result_generation_for(&self, session: &SessionRef) -> Option<u64> {
        let state = self.shared.state.lock().expect("app state");
        if let Ok(scoped) = SCOPED_CONVERSATION.try_with(Clone::clone) {
            return (scoped.session == *session
                && state.conversation.is_current(scoped.generation, session))
            .then_some(scoped.generation);
        }
        (state.conversation.session() == Some(session)).then(|| state.conversation.generation())
    }

    /// Capture the current open target and generation before an await whose
    /// result does not carry its originating generation.
    fn current_open_scope(&self) -> Option<(SessionRef, u64)> {
        let state = self.shared.state.lock().expect("app state");
        if let Ok(scoped) = SCOPED_CONVERSATION.try_with(Clone::clone) {
            return state
                .conversation
                .is_current(scoped.generation, &scoped.session)
                .then_some((scoped.session, scoped.generation));
        }
        state
            .conversation
            .session()
            .cloned()
            .map(|session| (session, state.conversation.generation()))
    }

    fn capabilities(&self) -> (Option<SessionCapabilities>, bool) {
        let state = self.shared.state.lock().expect("app state");
        (
            state.conversation.capabilities().cloned(),
            state.conversation.running(),
        )
    }

    /// Execute one user intent only while `target` is still the open
    /// conversation at the exact open generation the caller observed.
    ///
    /// The target and generation are checked before dispatch and then bound to
    /// the task for the duration of the action. Conversation handlers resolve
    /// their target through that binding, so reopening the same session or
    /// switching sessions on another thread cannot retarget the action.
    pub async fn dispatch_scoped(
        &self,
        target: &SessionRef,
        generation: u64,
        action: AppAction,
    ) -> AppResult<()> {
        let (open, open_generation) = self.session_scope()?;
        if &open != target || open_generation != generation {
            return Err(AppError::new(ErrorCode::NotOpen));
        }
        SCOPED_CONVERSATION
            .scope(
                ScopedConversationTarget {
                    session: target.clone(),
                    generation,
                },
                self.dispatch(action),
            )
            .await
    }

    /// Record a terminal access failure in the Shell projection. Other errors
    /// leave the state unchanged; successful actions do not clear it.
    fn record_access_failure(&self, error: &AppError) {
        let access = match error.code {
            ErrorCode::Revoked => AccessState::Revoked,
            ErrorCode::ProtocolIncompatible => AccessState::UpgradeRequired(error.clone()),
            _ => return,
        };
        // The marker makes the failure win over any authoritative load that was
        // already in flight when it landed (see `ShellStore::record_access_failure`).
        self.shared
            .update(|state| state.shell.record_access_failure(access));
    }

    /// Execute one user intent.
    pub async fn dispatch(&self, action: AppAction) -> AppResult<()> {
        if SCOPED_CONVERSATION.try_with(|_| ()).is_ok() {
            self.session_scope()?;
        }
        let result = match action {
            AppAction::Bootstrap => self.bootstrap().await,
            AppAction::Resume => self.resume().await,
            AppAction::NetworkRestored => self.network_restored().await,
            AppAction::RefreshShell => self.refresh_shell().await,
            AppAction::ConnectHost { host_id } => self.connect_host(&host_id).await,
            AppAction::DisconnectHost { host_id } => {
                self.shared.backend.disconnect_host(&host_id);
                self.shared.update(|state| {
                    state.shell.disconnect_host(&host_id);
                });
                Ok(())
            }
            AppAction::SetActiveHost { host_id } => {
                self.shared
                    .update(|state| state.shell.set_active_host(host_id));
                Ok(())
            }
            AppAction::SelectDefaultHost { host_id } => self.select_default_host(&host_id).await,
            AppAction::StartHostMonitor { host_ids } => self.start_host_monitor(host_ids).await,
            AppAction::StopHostMonitor => self.stop_host_monitor().await,
            AppAction::ForgetDevice => self.forget_identity(ForgetMode::Device).await,
            AppAction::ForgetLocalDevice => self.forget_identity(ForgetMode::LocalOnly).await,
            AppAction::RevokeDevice => self.revoke_device().await,
            AppAction::RevokeCloudHost { host_id } => self.revoke_cloud_host(&host_id).await,
            AppAction::RemoveStandaloneHost { host_id } => {
                self.remove_standalone_host(&host_id).await
            }
            AppAction::PairingStart { invitation } => self.pairing_start(&invitation).await,
            AppAction::PairingSubmit { uri } => self.pairing_submit(&uri).await,
            AppAction::PairingDecide {
                approved,
                expected_fingerprint,
            } => {
                self.pairing_decide(approved, expected_fingerprint.as_deref())
                    .await
            }
            AppAction::PairingCancel => self.pairing_cancel(),
            AppAction::CloudAuthStart { environment } => {
                self.cloud_auth_start(false, &environment).await
            }
            AppAction::CloudAuthStartAndroid { environment } => {
                self.cloud_auth_start(true, &environment).await
            }
            AppAction::CloudAuthStartFromInstance => self.cloud_auth_start_from_instance().await,
            AppAction::CloudAuthRecover => self.cloud_auth_recover().await,
            AppAction::CloudAuthComplete { callback_url } => {
                self.cloud_auth_complete(&callback_url).await
            }
            AppAction::CloudAuthCancel => self.cloud_auth_cancel().await,
            AppAction::RefreshCloudAccount => self.refresh_cloud_account().await,
            AppAction::CloudSignOut => self.cloud_sign_out().await,
            AppAction::CloudAccountSessions => self.cloud_account_sessions().await,
            AppAction::CloudRevokeSession { session_id } => {
                self.cloud_revoke_session(Some(&session_id)).await
            }
            AppAction::CloudRevokeAllSessions => self.cloud_revoke_session(None).await,
            AppAction::CloudDirectory => self.cloud_directory().await,
            AppAction::CloudDevices => self.cloud_devices().await,
            AppAction::CloudRevokeDevice { client_id } => {
                self.cloud_revoke_device(&client_id).await
            }
            AppAction::CloudRemoveHost { host_id } => self.cloud_remove_host(&host_id).await,
            AppAction::ConnectCloud { host_id } => self.connect_cloud(&host_id).await,
            AppAction::LoadSessions { host_id } => self.load_sessions(&host_id).await,
            AppAction::LoadSessionsFor { host_id, cwd } => {
                self.load_sessions_for(&host_id, cwd.as_deref()).await
            }
            AppAction::LoadMoreSessions { host_id } => self.load_more_sessions(&host_id).await,
            AppAction::SetSessionAgentFilter { host_id, agent_id } => {
                self.reload_sessions_after_change(Some(&host_id), |list| {
                    list.set_agent_filter(agent_id.as_deref())
                })
                .await
            }
            AppAction::SetSessionWorkspaceFilter { host_id, cwd } => {
                self.reload_sessions_after_change(Some(&host_id), |list| {
                    list.set_cwd_filter(cwd.as_deref())
                })
                .await
            }
            AppAction::SearchSessions { query } => {
                self.reload_sessions_after_change(None, |list| list.set_query(&query))
                    .await
            }
            AppAction::SetShowsArchived { shows_archived } => {
                self.reload_sessions_after_change(None, |list| {
                    list.set_shows_archived(shows_archived)
                })
                .await
            }
            AppAction::OpenConversation { session } => self.open_conversation(&session).await,
            AppAction::PauseConversation => {
                self.shared.stop_observation();
                self.cancel_wait();
                let (session, snapshots) = self.shared.mutate(|state| {
                    let session = state.conversation.session().cloned();
                    state.conversation.pause();
                    session
                });
                let deltas = session
                    .map(|session| vec![LiveDelta::PreviewCleared { session }])
                    .unwrap_or_default();
                self.shared.publish(snapshots, deltas);
                Ok(())
            }
            AppAction::ReconnectConversation => self.reconnect_conversation().await,
            AppAction::CloseConversation => {
                self.shared.stop_observation();
                let ((session, dropped_uploads), snapshots) = self.shared.mutate(|state| {
                    let session = state.conversation.session().cloned();
                    let dropped: Vec<_> = state
                        .conversation
                        .drain_pending_sent_uploads()
                        .into_iter()
                        .filter(|upload| {
                            !state.outbox.references_staging_path(&upload.staging_path)
                        })
                        .collect();
                    state.close_conversation();
                    (session, dropped)
                });
                conversation::delete_staged_uploads(&dropped_uploads);
                let deltas = session
                    .map(|session| vec![LiveDelta::PreviewCleared { session }])
                    .unwrap_or_default();
                self.shared.publish(snapshots, deltas);
                Ok(())
            }
            AppAction::LoadOlderHistory => self.load_older_history().await,
            AppAction::LoadCachedHistory => self.load_cached_history().await,
            AppAction::SetDelivery { delivery } => self.set_delivery(delivery),
            AppAction::SetDefaultRunningDelivery { delivery } => {
                self.set_default_running_delivery(delivery)
            }
            AppAction::LoadDraft { session } => self.load_draft(&session).await,
            AppAction::SaveDraft { session, text } => self.save_draft(&session, &text).await,
            AppAction::ClearDraft { session } => self.clear_draft(&session).await,
            AppAction::RemoteBrowser { action } => match action {
                crate::app_state::action::RemoteBrowserAction::Open {
                    host_id,
                    mode,
                    initial_path,
                    workspace_path,
                    initial_selected_paths,
                } => {
                    self.open_remote_browser(
                        &host_id,
                        mode,
                        initial_path,
                        workspace_path,
                        initial_selected_paths,
                    )
                    .await
                }
                crate::app_state::action::RemoteBrowserAction::Navigate { path } => {
                    self.remote_browser_navigate(&path).await
                }
                crate::app_state::action::RemoteBrowserAction::SelectAnchor { anchor } => {
                    self.remote_browser_select_anchor(anchor).await
                }
                crate::app_state::action::RemoteBrowserAction::Search { query } => {
                    self.remote_browser_search(&query).await
                }
                crate::app_state::action::RemoteBrowserAction::SetFilter { filter } => {
                    self.remote_browser_set_filter(filter)
                }
                crate::app_state::action::RemoteBrowserAction::ToggleSelect { path } => {
                    self.remote_browser_toggle_select(&path)
                }
                crate::app_state::action::RemoteBrowserAction::ClearSelection => {
                    self.remote_browser_clear_selection()
                }
                crate::app_state::action::RemoteBrowserAction::CreateFolder { name } => {
                    self.remote_browser_create_folder(&name).await
                }
                crate::app_state::action::RemoteBrowserAction::ApplySelection => {
                    self.remote_browser_apply_selection()
                }
                crate::app_state::action::RemoteBrowserAction::Refresh => {
                    self.remote_browser_refresh().await
                }
                crate::app_state::action::RemoteBrowserAction::LoadMore => {
                    self.remote_browser_load_more().await
                }
                crate::app_state::action::RemoteBrowserAction::Close => self.close_remote_browser(),
            },
            AppAction::UpdateComposerCursor { text, cursor_utf16 } => {
                self.update_composer_cursor(text, cursor_utf16).await
            }
            AppAction::ApplyComposerCompletion { item_id } => {
                self.apply_composer_completion(&item_id).await
            }
            AppAction::DismissComposerCompletion => {
                let (session, generation) = self.session_scope()?;
                self.shared
                    .update_conversation(generation, &session, |conv| {
                        // Dismiss is a newer composer intent than any in-flight
                        // `@` probe for this popup; its late answer must not
                        // recreate the popup.
                        self.shared
                            .composer_input_seq
                            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
                        conv.dismiss_completion();
                    });
                Ok(())
            }
            AppAction::LoadComposerCommands { session } => {
                self.load_composer_commands(&session).await
            }
            AppAction::StageLocalUpload {
                staging_path,
                name,
                media_type,
                size_bytes,
                kind,
            } => {
                self.stage_local_upload(staging_path, name, media_type, size_bytes, kind)
                    .await
            }
            AppAction::RemoveDraftItem { id } => self.remove_draft_item(&id).await,
            AppAction::SendMessage { text, delivery } => self.send_message(&text, delivery).await,
            AppAction::ResendMessage { text, item_id } => {
                self.resend_message(&text, item_id.as_deref()).await
            }
            AppAction::Interrupt => self.interrupt().await,
            AppAction::RefreshCommand => self.refresh_command().await,
            AppAction::DiscardLocalItem {
                item_id,
                restore_to_draft,
            } => {
                let (session, generation) = self.session_scope()?;
                let (orphaned, removed_outbox) = self.shared.mutate_mut(|state| {
                    if state.conversation.is_current(generation, &session) {
                        let outbox_removed = state.outbox.remove(&item_id);
                        let mut orphaned = state
                            .conversation
                            .discard_local_item_with_restore(&item_id, restore_to_draft);
                        if !restore_to_draft {
                            if let Some(entry) = &outbox_removed {
                                for upload in &entry.attachments.local_uploads {
                                    if !orphaned
                                        .iter()
                                        .any(|u| u.staging_path == upload.staging_path)
                                    {
                                        orphaned.push(upload.clone());
                                    }
                                }
                            }
                            orphaned.retain(|upload| {
                                !state.outbox.references_staging_path(&upload.staging_path)
                            });
                        }
                        (orphaned, outbox_removed.is_some())
                    } else {
                        (Vec::new(), false)
                    }
                });
                if removed_outbox {
                    let _ = self.shared.backend.delete_outbox_entry(&item_id).await;
                }
                if restore_to_draft {
                    self.persist_draft_document(&session).await;
                } else {
                    conversation::delete_staged_uploads(&orphaned);
                }
                Ok(())
            }
            AppAction::RecoverSend => self.recover_send().await,
            AppAction::RetryContentRead => self.retry_content_read().await,
            AppAction::RecoverRetainedSend {
                operation_id,
                follow,
            } => self.recover_retained_send(&operation_id, follow).await,
            AppAction::ReadHistoryMessage { reference } => {
                self.read_history_message(reference).await
            }
            AppAction::WaitForQuiescence { timeout_ms } => {
                self.wait_for_quiescence(timeout_ms).await
            }
            AppAction::CancelWait => {
                self.session_scope()?;
                self.cancel_wait();
                Ok(())
            }
            AppAction::RefreshQueue => self.refresh_queue().await,
            AppAction::QueueAction {
                item_id,
                action,
                text,
            } => self.queue_action(&item_id, action, text.as_deref()).await,
            AppAction::Approve { approval_id } => self.resolve_approval(&approval_id, true).await,
            AppAction::Reject { approval_id } => self.resolve_approval(&approval_id, false).await,
            AppAction::AnswerQuestions { batch_id, answers } => {
                self.answer_questions(&batch_id, answers).await
            }
            AppAction::CancelQuestion { batch_id } => self.cancel_question(&batch_id).await,
            AppAction::LoadModelCatalog => self.load_model_catalog().await,
            AppAction::LoadSessionDetails { session } => self.load_session_details(&session).await,
            AppAction::LoadSessionAgents { host_id } => self.load_session_agents(&host_id).await,
            AppAction::LoadSessionCreateAgents { host_id } => {
                self.load_session_create_agents(&host_id).await
            }
            AppAction::LoadSessionCreateSupport { host_id } => {
                self.load_session_create_support(&host_id).await
            }
            AppAction::LoadHostModelCatalog {
                host_id,
                instance_id,
            } => {
                self.load_host_model_catalog(&host_id, instance_id.as_deref())
                    .await
            }
            AppAction::LoadSessionModelCatalog { session } => {
                self.load_session_model_catalog(&session).await
            }
            AppAction::LoadSessionModel { session } => self.load_session_model(&session).await,
            AppAction::ReadSessionModel => self.read_session_model().await,
            AppAction::SelectModel {
                provider,
                model,
                effort,
            } => {
                self.select_model(&provider, &model, effort.as_deref())
                    .await
            }
            AppAction::SelectModelAt {
                session,
                provider,
                model,
                effort,
            } => {
                self.select_model_at(&session, &provider, &model, effort.as_deref())
                    .await
            }
            AppAction::ClearStaleCatalog => {
                self.shared
                    .update(|state| state.session_management.clear_stale());
                Ok(())
            }
            AppAction::CreateSession { host_id, request } => {
                self.create_session(&host_id, request).await
            }
            AppAction::ForkSession => self.fork_session().await,
            AppAction::ForkSessionAt { session } => self.fork_session_at(&session).await,
            AppAction::DescribeAttachment {
                session,
                attachment_ref,
            } => self.describe_attachment(&session, &attachment_ref).await,
            AppAction::BeginAttachmentDownload {
                session,
                attachment_ref,
                destination,
                file_name,
                overwrite,
                media_type,
                name,
            } => self.begin_attachment_download(
                &session,
                &attachment_ref,
                destination,
                file_name,
                overwrite,
                &media_type,
                &name,
            ),
            AppAction::AttachmentTransfer {
                session,
                attachment_ref,
                timeout_ms,
            } => {
                self.attachment_transfer(&session, &attachment_ref, timeout_ms)
                    .await
            }
            AppAction::CancelAttachment {
                session,
                attachment_ref,
            } => {
                self.cancel_attachment(&session, &attachment_ref);
                Ok(())
            }
            AppAction::RecordAttachmentExport {
                session,
                attachment_ref,
                outcome,
                generation,
            } => {
                self.shared.update(|state| {
                    state
                        .attachments
                        .record_export(&session, &attachment_ref, generation, outcome);
                });
                Ok(())
            }
            AppAction::EnsureAttachmentCached {
                session,
                cache_key,
                attachment_ref,
                media_type,
                name,
                size,
                network_tier,
                manual,
            } => self.ensure_attachment_cached(
                &session,
                &cache_key,
                &attachment_ref,
                &media_type,
                &name,
                size,
                network_tier,
                manual,
            ),
            AppAction::CancelQueuedAutoAttachment { session, cache_key } => {
                self.cancel_queued_auto_attachment(&session, &cache_key)
            }
            AppAction::LoadRetainedOperations => self.load_retained_operations().await,
            AppAction::RecoverPendingCommand { operation_id } => {
                self.recover_pending_command(&operation_id).await
            }
            AppAction::LoadDiagnostics => self.load_diagnostics().await,
            AppAction::RefreshDiagnostics => self.refresh_diagnostics().await,
            AppAction::ClearDiagnostics => self.clear_diagnostics().await,
            AppAction::ExportDiagnostics { path } => self.export_diagnostics(&path).await,
            AppAction::LoadCachedMessageCount { session } => {
                self.load_cached_message_count(&session).await
            }
            AppAction::SetPushRegistration {
                platform,
                bundle_id,
                environment,
                device_token,
                push_to_start_token,
                preferences,
            } => {
                self.set_push_registration(crate::app_state::backend::PushRegistrationRequest {
                    platform,
                    bundle_id,
                    environment,
                    device_token,
                    push_to_start_token,
                    preferences,
                })
                .await
            }
            AppAction::ClearPushRegistration => self.clear_push_registration().await,
            AppAction::SetLiveActivityRegistration {
                session,
                route_key,
                activity_token,
                started_at_unix_ms,
            } => {
                self.set_live_activity_registration(
                    session,
                    route_key,
                    activity_token,
                    started_at_unix_ms,
                )
                .await
            }
            AppAction::AckSessionAlert { event_id } => {
                // Unknown and empty ids are a safe no-op: `ack_session_alert`
                // reports change, so nothing is published when the id does not
                // match a pending reminder.
                self.shared
                    .update(|state| state.ack_session_alert(&event_id));
                Ok(())
            }
        };
        if let Err(error) = &result {
            self.record_access_failure(error);
        }
        result
    }

    /// Report what one invitation would do without starting a pairing attempt.
    ///
    /// A shell calls this from the camera/paste flow so the confirmation sheet
    /// is driven by Core policy: plaintext warning, local-network hint and a
    /// bound-origin conflict. Nothing is persisted and no network call happens.
    pub async fn pairing_preflight(&self, uri: &str) -> AppResult<InvitationPreflight> {
        self.shared
            .backend
            .pairing_preflight(uri)
            .await
            .map_err(AppError::from)
    }
}

/// Map Core's proof-backed reply onto the snapshot vocabulary.
fn send_reply_view(reply: &SendReply) -> AppSendReply {
    match reply {
        SendReply::Pending => AppSendReply::Pending,
        SendReply::Committed { reference } => AppSendReply::Committed {
            reference: AppMessageReference::from_core(reference),
        },
        SendReply::InputRequired {
            kinds,
            operation,
            session,
        } => AppSendReply::InputRequired {
            kinds: kinds
                .iter()
                .map(|kind| {
                    match kind {
                        InputKind::Approval => "approval",
                        InputKind::Question => "question",
                        InputKind::Other => "other",
                    }
                    .to_owned()
                })
                .collect(),
            operation: operation.clone(),
            session: SessionRef::new(session.host_id.clone(), session.session_id.clone()),
        },
        SendReply::Uncertain => AppSendReply::Uncertain,
    }
}

impl Shared {
    fn mutate_mut<T>(&self, change: impl FnOnce(&mut AppState) -> T) -> T {
        let (value, snapshots) = self.mutate(change);
        self.publish(snapshots, Vec::new());
        value
    }

    fn apply_attachment_progress(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        progress: DownloadProgress,
    ) {
        let transfer = self
            .commit(token, |state| {
                if !state.attachments.is_active(session, attachment_ref)
                    || !state
                        .attachments
                        .is_current_generation(session, attachment_ref, generation)
                {
                    return None;
                }
                state.attachments.progress(
                    session,
                    attachment_ref,
                    generation,
                    progress.received,
                    progress.total,
                );
                state.attachments.get(session, attachment_ref).cloned()
            })
            .flatten();
        if let Some(transfer) = transfer {
            self.attachment_changed.notify_waiters();
            self.publish(
                Vec::new(),
                vec![LiveDelta::TransferProgress {
                    session: session.clone(),
                    // Publish the freshest occurrence handle, which is what the
                    // shell's transfer lookup keys on, not the stable key.
                    attachment_ref: transfer.attachment_ref.clone(),
                    received: transfer.received,
                    total: transfer.total,
                    state: transfer.state,
                }],
            );
        }
    }

    fn finish_download(
        &self,
        token: &ScopeToken,
        session: &SessionRef,
        attachment_ref: &str,
        generation: u64,
        cancellation: &Cancellation,
        result: crate::api::CoreResult<DownloadOutcome>,
    ) {
        {
            let key = (session.clone(), attachment_ref.to_owned());
            let mut downloads = self.downloads.lock().expect("download lock");
            match downloads.get(&key) {
                Some(current) if current.same(cancellation) => {
                    downloads.remove(&key);
                }
                _ => return,
            }
        }
        let state_after = self
            .commit(token, |state| match result {
                Ok(outcome) => {
                    if !state
                        .attachments
                        .complete(session, attachment_ref, generation, &outcome)
                    {
                        return None;
                    }
                    state.attachments.get(session, attachment_ref).cloned()
                }
                Err(error) => {
                    let app_error = AppError::from(error);
                    let applied = if app_error.code == ErrorCode::Cancelled {
                        state
                            .attachments
                            .cancel_generation(session, attachment_ref, generation)
                    } else {
                        state
                            .attachments
                            .fail(session, attachment_ref, generation, app_error)
                    };
                    applied
                        .then(|| state.attachments.get(session, attachment_ref).cloned())
                        .flatten()
                }
            })
            .flatten();
        if let Some(transfer) = state_after {
            self.attachment_changed.notify_waiters();
            self.publish(
                Vec::new(),
                vec![LiveDelta::TransferProgress {
                    session: session.clone(),
                    attachment_ref: attachment_ref.to_owned(),
                    received: transfer.received,
                    total: transfer.total,
                    state: transfer.state,
                }],
            );
        }
    }
}

fn wait_phase(result: crate::api::CoreResult<WaitObservation>) -> WaitPhase {
    match result {
        Ok(observation) => match observation.reason {
            WaitReason::Idle => WaitPhase::Quiescent,
            WaitReason::Timeout => WaitPhase::TimedOut,
            WaitReason::InputRequired => {
                if observation
                    .state
                    .pending_input
                    .contains(&InputKind::Approval)
                {
                    WaitPhase::ApprovalInput
                } else if observation
                    .state
                    .pending_input
                    .contains(&InputKind::Question)
                {
                    WaitPhase::QuestionInput
                } else {
                    WaitPhase::Quiescent
                }
            }
        },
        Err(crate::api::CoreError::Timeout) => WaitPhase::TimedOut,
        Err(_) => WaitPhase::Failed,
    }
}

mod attachments_and_diagnostics;
mod conversation;
mod remote_browser;
mod session_management;
mod shell;

pub(super) fn sync_session_list_from_conversation(
    state: &mut AppState,
    session: &SessionRef,
    conv: &crate::app_state::snapshot::ConversationSnapshot,
) {
    let needs_confirmation = conv.approvals.iter().any(|approval| approval.actionable)
        || conv.questions.batches.iter().any(|batch| batch.answerable);
    let queued_prompts = conv.queue.as_ref().map(|queue| queue.items.len() as u32);
    state.session_list.sync_live_status(
        &session.host_id,
        &session.session_id,
        needs_confirmation,
        conv.running,
        queued_prompts,
    );
}

/// Project the open conversation's live state into the surrounding session
/// list. An unloaded queue keeps the Host-known count instead of reporting 0.
pub(super) fn sync_conversation_session_list(state: &mut AppState, session: &SessionRef) {
    if state.conversation.session() != Some(session) {
        return;
    }
    let (running, needs_confirmation, queued_prompts) = state.conversation.live_session_status();
    state.session_list.sync_live_status(
        &session.host_id,
        &session.session_id,
        needs_confirmation,
        running,
        queued_prompts,
    );
}

#[cfg(test)]
mod tests;
