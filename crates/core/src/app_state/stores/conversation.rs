//! Conversation store: history + live merge, optimistic sends, queue,
//! approvals and questions.

use crate::api::{
    ApprovalInfo, CommandHandle, HistoryContinuity, HistorySnapshot, OnlineStatus, PendingQueue,
    PendingQueueAction, QuestionBatchInfo, QuestionFreshness as CoreFreshness, QuestionView,
    SessionCapabilities, SessionEvent, SessionEventPayload,
};
use crate::conversation::{
    Approval, AttemptOutcome, ConversationMessage, HistoryAvailability, HistoryUnavailability,
    RunPhase, ViewUpdate,
};
use crate::history::{HistoryPage, HistorySource};

use crate::app_state::backend::{DraftDocument, SendAttachments};
use crate::app_state::delta::LiveDelta;
use crate::app_state::error::{AppError, ErrorCode};
use crate::app_state::policy::CapabilityProjection;
use crate::app_state::snapshot::{
    ActivityProjection, AppCommandStatus, AppCommandView, AppCompletionItem, AppCompletionStatus,
    AppCompletionTrigger, AppDeliveryChoice, AppDraftLocalUpload, AppDraftLocalUploadKind,
    AppDraftRemoteRef, AppDraftUploadState, AppQuestionBatchView, AppQuestionFreshness,
    AppQuestionItemView, AppQuestionOptionView, AppQuestionsView, ApprovalItem, AttachmentSummary,
    AttentionSessionTarget, BlockPayload, ComposerCapabilities, ComposerCompletionSnapshot,
    ConversationAvailability, ConversationSnapshot, HistoryView, ItemRole, ItemState, LivePreview,
    LoadStatus, PreviewKind, QueueItemAction, QueueItemView, QueueView, QuotaState,
    SessionActivityPhase, SessionRef, TimelineItem, WaitPhase, WaitView, WatchView,
};
use crate::app_state::stores::completion::{
    commit_item, detect_trigger, filter_slash_items, CompletionCommit, DetectedTrigger,
};
use crate::app_state::stores::draft_attachments::{
    merge_remote_refs, validate_send_attachments, validate_staged_upload,
};
use crate::app_state::stores::op_fence::{OpFence, OpToken};
#[cfg(test)]
use crate::app_state::timeline::optimistic_user_item;
use crate::app_state::timeline::{
    apply_preview, has_committed_overlap, has_committed_tool, insert_committed, is_optimistic,
    item_from_message, merge_tail_history, optimistic_user_item_with_attachments, prepend_history,
    reconcile_optimistic, replace_history, text_of, EmptyReplacement,
};

/// One submission from this client, identified before the Host answers.
type SendId = String;

/// Upper bound on the transcript window retained in memory.
///
/// History pages load into the same ordered timeline as the live tail, so
/// without a bound a long browsing session keeps every loaded page resident and
/// every structural snapshot copies it across the FFI. Bounding the window is
/// the single policy that keeps both costs fixed.
pub(crate) const WINDOW_MAX_ITEMS: usize = 1_000;
/// Upper bound on block text retained by the window. Tool output dominates here,
/// so an item count alone would not bound memory.
pub(crate) const WINDOW_MAX_TEXT_BYTES: usize = 4 * 1024 * 1024;

/// Bytes of display text in one timeline item. Approximate on purpose: it only
/// has to bound growth, not account for allocator overhead.
fn item_text_bytes(item: &TimelineItem) -> usize {
    item.blocks
        .iter()
        .map(|block| match &block.payload {
            BlockPayload::Text { text } | BlockPayload::Reasoning { text } => text.len(),
            BlockPayload::Tool {
                summary,
                progress,
                failure_code,
                output,
                ..
            } => {
                summary.as_deref().map_or(0, str::len)
                    + progress.as_deref().map_or(0, str::len)
                    + failure_code.as_deref().map_or(0, str::len)
                    + output.as_deref().map_or(0, str::len)
            }
            BlockPayload::Notice { summary, .. } => summary.as_deref().map_or(0, str::len),
            BlockPayload::Attachment {
                media_type, name, ..
            } => media_type.len() + name.len(),
        })
        .sum()
}

/// Lifecycle of one submission. Terminal entries stay in `sends` so an event
/// that arrives late can still be attributed to the submission it belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum SendState {
    /// Submitted locally; no Host receipt has been applied yet. A retryable
    /// failure stays here because the Host may still apply it.
    Queued,
    /// The Host accepted the submission.
    Accepted,
    /// The Host reported the submission settled. Its turn may keep running.
    Settled,
    /// A terminal local failure ended the submission.
    Failed,
    /// The Host rejected the submission.
    Rejected,
}

#[derive(Debug, Clone)]
struct Send {
    id: SendId,
    /// Submission order. A later submission always wins the current turn.
    sequence: u64,
    operation_id: Option<String>,
    text: String,
    delivery: AppDeliveryChoice,
    interrupt_after_send: bool,
    /// The command-lane outcome for this submission has not arrived yet.
    ///
    /// A live commit can settle the message before its receipt; while this is
    /// true the receipt (or the live-commit convergence) owns reporting the
    /// outcome and any deferred stop, so an event must not dispatch it early.
    receipt_pending: bool,
    state: SendState,
    /// A submission whose outcome this client cannot know from the command
    /// lane: a hydrated `Uncertain` outbox row, a nonterminal runtime send
    /// failure (`Timeout`/`UnknownResult`), or an `Uncertain` send receipt. It
    /// stays `Queued` so a recovered or late receipt can still settle it, but
    /// it must not own the deferred-stop gate or arm a new deferred stop: no
    /// receipt is coming to release it unless the Host proves the send, so it
    /// would latch the gate closed for the whole conversation. An accepted
    /// proof still makes an already-armed pre-timeout stop claimable.
    outcome_unknown: bool,
    /// This submission alone projects a running turn until the Host answers.
    optimistic: bool,
    /// This submission already owned a turn; one submission starts at most one.
    owns_turn: bool,
    /// Attachment payload retained for a retry or a queued resubmission.
    attachments: SendAttachments,
}

/// Which locally dispatched operation owns the shared composer command banner.
#[derive(Clone, Copy, Debug, Default, PartialEq, Eq)]
enum CommandOwnerKind {
    #[default]
    None,
    Send,
    Interrupt,
    Auxiliary,
}

/// Upper bound on stops carried across conversation switches while their send
/// proof is still outstanding.
const CARRIED_DEFERRED_STOPS: usize = 8;
/// Upper bound on same-text committed user identities remembered as the
/// carried stop's baseline.
const CARRIED_BASELINE_MATCHES: usize = 32;

/// First visible text block of a committed user message, matching the
/// timeline's `text_of` identity for the same content.
pub(crate) fn message_text_block(message: &ConversationMessage) -> Option<&str> {
    message
        .blocks
        .iter()
        .find_map(|block| match &block.content {
            Some(crate::conversation::content_block::Content::Text(text)) => {
                Some(text.text.as_str())
            }
            _ => None,
        })
}

/// A stop armed on a turn-starting send that was in flight when the user
/// switched conversations. Its proofs still belong to the submitting session.
#[derive(Debug, Clone, PartialEq, Eq)]
struct CarriedDeferredStop {
    session: SessionRef,
    client_id: String,
    operation_id: Option<String>,
    text: String,
    /// Newest committed timeline identity when the stop was carried. A
    /// reopened baseline only proves this send from a matching committed user
    /// message that appears after this point.
    baseline_tail: Option<String>,
    /// Committed user-message identities with the same text that were already
    /// visible when the stop was carried, so reopening cannot mistake an older
    /// identical message for this send.
    known_user_ids: Vec<String>,
    /// Observation generation the submitting conversation was open under when
    /// the stop was carried; a live commit proof from a stale generation
    /// cannot claim it.
    origin_generation: u64,
    /// True once a live commit has proved the send after the conversation
    /// switched away or reopened without its transient `Send` row.
    live_committed: bool,
    /// True once the live-commit proof dispatched the deferred stop on the
    /// reopened conversation. The entry remains as proof until the submitting
    /// command lane settles so its outcome converges instead of reporting a
    /// send failure, but it can never dispatch a second interrupt.
    stop_dispatched: bool,
}

/// Cross-store display evidence for the open conversation.
///
/// The timeline screen renders one snapshot, so Core resolves the title,
/// workspace folder and Multi-Agent flag the shell used to join from the
/// session-list, management and shell stores. Refreshed once per transition by
/// [`crate::app_state::stores::AppState::reconcile_conversation_display`].
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub(crate) struct ConversationDisplay {
    /// Resolved navigation-bar title.
    pub title: Option<String>,
    /// Folder name of the working directory shown in the empty state.
    pub workspace_name: Option<String>,
    /// True when the Host exposes more than one Agent.
    pub is_multi_agent: bool,
    /// Another session of the active Host waiting for user confirmation.
    pub next_attention_session: Option<AttentionSessionTarget>,
}

/// The session's executing turn, as far as this client can attribute it.
#[derive(Debug, Clone, Default)]
struct Turn {
    /// The submission that started the current turn, when attributable. An
    /// unset owner is a Host turn this client did not start.
    owner: Option<SendId>,
    /// The Host reports a turn in progress.
    host_running: bool,
    /// The Host explicitly reported an active `RunPhase` via `ViewUpdate::State`
    /// (pushed on `turn/start` and cleared on `turn/end` -> `RunPhase::Idle`).
    authoritative_running: bool,
}

/// Phase inputs the conversation store derives for the activity reconciler.
///
/// The derivation lives here because the store is the single authority over
/// approvals, questions, the running turn and the last finished turn. The
/// reconciler only resolves display labels and stable timestamps around it.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct ActivityInputs {
    pub(crate) phase: SessionActivityPhase,
    pub(crate) pending_count: u32,
}

pub(crate) struct ConversationStore {
    revision: u64,
    open_generation: u64,
    session: Option<SessionRef>,
    status: LoadStatus,
    error: Option<AppError>,
    availability: ConversationAvailability,
    agent_name: Option<String>,
    agent_origin: Option<String>,
    display: ConversationDisplay,
    capabilities: Option<SessionCapabilities>,
    turn: Turn,
    /// Submissions for the open conversation, in submission order. Terminal
    /// entries stay until `open`/`close` so a late event can be attributed.
    sends: Vec<Send>,
    /// Stops armed on in-flight sends of a conversation that was switched away
    /// from. The send proof that settles such a send still dispatches the stop
    /// to the submitting session instead of losing the user's request.
    carried_deferred_stops: Vec<CarriedDeferredStop>,
    interrupting: bool,
    selected_delivery: Option<AppDeliveryChoice>,
    /// The instance's configured delivery mode while the Agent is running.
    ///
    /// Instance-level preference, not conversation state: it is owned by the
    /// shell's configuration and forwarded through
    /// `AppAction::SetDefaultRunningDelivery`. `open`, `close`, `pause` and
    /// reconnect never reset it, and a full identity reset keeps it too: the
    /// shell re-dispatches it on every bridge activation, so Core never reads
    /// the shell's config file and the value is never stale after a reset.
    default_running_delivery: AppDeliveryChoice,
    timeline: Vec<TimelineItem>,
    preview: LivePreview,
    draft: Option<String>,
    /// Unified `/` and `@` completion popup state, when one is open.
    completion: Option<ComposerCompletionSnapshot>,
    /// The owning Agent's `/` catalog for the open session.
    completion_catalog: Vec<AppCompletionItem>,
    /// The Session Host advertises remote filesystem browsing.
    completion_can_browse_host: bool,
    /// Staged local attachments of the composer draft.
    draft_local_uploads: Vec<AppDraftLocalUpload>,
    /// Target UTF-16 caret offset after a Core-driven draft rewrite.
    draft_cursor_utf16: Option<u32>,
    /// Remote Host references of the composer draft.
    draft_remote_refs: Vec<AppDraftRemoteRef>,
    /// Recently accepted local uploads awaiting committed user message arrival
    /// so Core can seed its attachment cache without re-downloading from Host.
    pending_sent_uploads: Vec<AppDraftLocalUpload>,
    /// Monotonic identity for staged upload rows.
    upload_counter: u64,
    queue: Option<QueueView>,
    queue_status: LoadStatus,
    queue_error: Option<AppError>,
    /// Scopes concurrent queue refreshes so only the newest response applies.
    queue_fence: OpFence,
    /// Number of authoritative queue reads applied. A local projection's
    /// rollback is only safe while no read has landed since it was applied: a
    /// read is newer truth, while another projection is not.
    queue_read_epoch: u64,
    /// Monotone identity of locally projected queue mutations.
    queue_mutation_seq: u64,
    /// Pre-mutation queue items captured when the first still-pending mutation
    /// began. Every pending operation is folded over this base in dispatch
    /// order to produce the displayed items, so overlapping rollbacks commute.
    queue_mutation_base: Option<Vec<QueueItemView>>,
    /// Locally projected queue mutations that are still in flight (or were
    /// accepted and await an authoritative read). A refusal removes only its
    /// own operation and recomputes the projection from the base.
    queue_pending_mutations: Vec<QueuePendingMutation>,
    approvals: Vec<ApprovalInfo>,
    approvals_loaded: bool,
    questions: QuestionView,
    /// Locally resolved approval versions and question batches. Observation
    /// snapshots that predate a successful command settlement must not revive
    /// a card the user already acted on.
    resolved_approvals: Vec<(String, i64)>,
    resolved_questions: Vec<(String, u64)>,
    command: AppCommandView,
    /// Local ownership of the shared composer command banner. A newer send or
    /// interrupt supersedes an older auxiliary approval/question/queue receipt
    /// so a slow non-send outcome can never overwrite the newer banner.
    command_owner_kind: CommandOwnerKind,
    command_owner_seq: u64,
    next_command_seq: u64,
    quota: Option<QuotaState>,
    history: HistoryView,
    history_continuation: Option<String>,
    history_projection: Option<String>,
    /// Monotone identity for one in-flight LoadOlderHistory request.
    history_epoch: u64,
    /// Active older-page request: `(token, expected_continuation,
    /// expected_projection)`. Invalidated by any authoritative history
    /// replacement or cached reload so a late response cannot splice across a
    /// replaced window or resurrect cleared rows.
    older_history_request: Option<(u64, Option<String>, Option<String>)>,
    /// The initial history baseline never loaded (no cached window). Live
    /// events may prove the watch is attached, but only a history snapshot or
    /// an explicit cached-history reload may clear the failure and make the
    /// conversation ready.
    history_availability: HistoryAvailability,
    /// The first authoritative online history baseline installed for this
    /// open/reconnect lifecycle. `Live` with this false is `Syncing`: the link
    /// is healthy and the page is still aligning content.
    history_aligned: bool,
    /// True once this open lifecycle has installed a committed baseline
    /// (cached history or a history snapshot). Outbox submissions capture the
    /// visible committed user ids as their "already present" baseline only
    /// when this is true; an empty timeline before any baseline is unknown, not
    /// proof that older same-text history is new.
    baseline_established: bool,
    /// Whether the committed window is known to cover the session's complete
    /// history: no older page is left unloaded and no memory-budget trim has
    /// dropped the head. Set only when an authoritative complete online history
    /// view installs the window (or older paging reaches the oldest online
    /// page). A cached transcript is a device-local subset and a bounded latest
    /// page is a window, so neither proves coverage. `baseline_user_messages`
    /// reports an incomplete baseline while this is false, keeping an outbox
    /// submission from treating an older look-alike outside the visible window
    /// as proof that its own send committed.
    baseline_covers_history: bool,
    /// True while a foreground resume reattaches an open conversation over an
    /// already-connected Host transport (short background trip). Projects
    /// `Syncing` instead of `Reconnecting` while `WatchReady` is in flight.
    reconnecting_with_live_transport: bool,
    watch: WatchView,
    wait: WaitView,
    /// The shell suspended live observation (app backgrounded). A foreground
    /// resume or network recovery reattaches this session; it is cleared as soon
    /// as a live observation or an explicit reopen takes over.
    paused: bool,
    /// Activity projection for the open conversation, owned by the activity
    /// reconciler; `None` while the session is historically idle.
    activity: Option<ActivityProjection>,
    /// Terminal phase of the most recent finished turn, until a new turn starts.
    last_turn_phase: Option<SessionActivityPhase>,
    client_counter: u64,
    /// Monotone counter bumped whenever the transcript window changes. Cheap
    /// attachment-path hydration is gated on `(attachments_revision,
    /// timeline_revision, open_generation)` so a draft/cursor edit never walks
    /// the timeline while a history replacement, live commit or localized
    /// path hydration still updates in the same transition.
    timeline_revision: u64,
    /// Key of the last gated attachment hydration pass.
    hydrated_attachment_key: Option<(u64, u64, u64)>,
    /// Display-reconciliation cache key: `(session_list revision,
    /// session_management revision, shell revision, open session)`. When all
    /// inputs are unchanged a keystroke skips the visible-row lookup and the
    /// inventory-wide next-attention scan.
    display_reconcile_key: Option<(u64, u64, u64, Option<SessionRef>)>,
    /// Test-only operation counters used by the PERF-1/PERF-3 regressions.
    /// They are per-store so parallel tests cannot contaminate each other.
    #[cfg(test)]
    snapshot_calls: std::sync::atomic::AtomicUsize,
    #[cfg(test)]
    hydration_item_visits: std::sync::atomic::AtomicUsize,
}

impl Default for ConversationStore {
    fn default() -> Self {
        Self {
            revision: 0,
            open_generation: 0,
            session: None,
            status: LoadStatus::Idle,
            error: None,
            availability: ConversationAvailability::Live,
            agent_name: None,
            agent_origin: None,
            display: ConversationDisplay::default(),
            capabilities: None,
            turn: Turn::default(),
            sends: Vec::new(),
            carried_deferred_stops: Vec::new(),
            interrupting: false,
            selected_delivery: None,
            default_running_delivery: AppDeliveryChoice::Queue,
            timeline: Vec::new(),
            preview: LivePreview::default(),
            draft: None,
            completion: None,
            completion_catalog: Vec::new(),
            completion_can_browse_host: false,
            draft_local_uploads: Vec::new(),
            draft_cursor_utf16: None,
            draft_remote_refs: Vec::new(),
            pending_sent_uploads: Vec::new(),
            upload_counter: 0,
            queue: None,
            queue_status: LoadStatus::Idle,
            queue_error: None,
            queue_fence: OpFence::default(),
            queue_read_epoch: 0,
            queue_mutation_seq: 0,
            queue_mutation_base: None,
            queue_pending_mutations: Vec::new(),
            approvals: Vec::new(),
            approvals_loaded: false,
            questions: QuestionView::loading(),
            resolved_approvals: Vec::new(),
            resolved_questions: Vec::new(),
            command: AppCommandView::default(),
            command_owner_kind: CommandOwnerKind::None,
            command_owner_seq: 0,
            next_command_seq: 0,
            quota: None,
            history: HistoryView::default(),
            history_continuation: None,
            history_projection: None,
            history_epoch: 0,
            older_history_request: None,
            history_availability: HistoryAvailability::Available,
            history_aligned: false,
            baseline_established: false,
            baseline_covers_history: false,
            reconnecting_with_live_transport: false,
            watch: WatchView::default(),
            wait: WaitView::default(),
            paused: false,
            activity: None,
            last_turn_phase: None,
            client_counter: 0,
            timeline_revision: 0,
            hydrated_attachment_key: None,
            display_reconcile_key: None,
            #[cfg(test)]
            snapshot_calls: std::sync::atomic::AtomicUsize::new(0),
            #[cfg(test)]
            hydration_item_visits: std::sync::atomic::AtomicUsize::new(0),
        }
    }
}

/// State captured when a queue mutation is projected locally, so a refused
/// Host mutation can withdraw exactly its own pending operation.
#[derive(Debug)]
pub(crate) struct QueueMutationRollback {
    read_epoch: u64,
    /// Identity of the pending operation; `None` when the mutation had no
    /// visible optimistic effect (for example a Promote of the first row).
    mutation_id: Option<u64>,
}

/// One locally projected queue mutation that has not settled yet.
#[derive(Debug, Clone)]
struct QueuePendingMutation {
    id: u64,
    item_id: String,
    action: PendingQueueAction,
    text: String,
}

/// Fold one mutation into a queue item list. This is the same projection the
/// optimistic update applies; replaying pending operations in dispatch order
/// over the pre-mutation base yields a commutative rollback for any mix of
/// Remove/Edit/Promote.
fn apply_queue_mutation(items: &mut Vec<QueueItemView>, mutation: &QueuePendingMutation) {
    match mutation.action {
        PendingQueueAction::Remove => {
            items.retain(|item| item.item_id != mutation.item_id);
        }
        PendingQueueAction::Edit => {
            if let Some(item) = items
                .iter_mut()
                .find(|item| item.item_id == mutation.item_id)
            {
                item.text = mutation.text.clone();
            }
        }
        PendingQueueAction::Promote => {
            if let Some(index) = items
                .iter()
                .position(|item| item.item_id == mutation.item_id)
            {
                if index > 0 {
                    let item = items.remove(index);
                    items.insert(0, item);
                }
            }
        }
    }
}

impl ConversationStore {
    pub(crate) fn revision(&self) -> u64 {
        self.revision
    }

    #[cfg(test)]
    pub(crate) fn reset_perf_counters(&self) {
        self.snapshot_calls
            .store(0, std::sync::atomic::Ordering::SeqCst);
        self.hydration_item_visits
            .store(0, std::sync::atomic::Ordering::SeqCst);
    }

    #[cfg(test)]
    pub(crate) fn perf_snapshot_calls(&self) -> usize {
        self.snapshot_calls
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    #[cfg(test)]
    pub(crate) fn perf_hydration_visits(&self) -> usize {
        self.hydration_item_visits
            .load(std::sync::atomic::Ordering::SeqCst)
    }

    fn bump(&mut self) {
        self.enforce_window();
        self.revision += 1;
    }

    fn window_text_bytes(&self) -> usize {
        self.timeline.iter().map(item_text_bytes).sum()
    }

    /// Display-text bytes currently held by the window. Exposed for the
    /// property test that keeps the bound honest.
    #[cfg(test)]
    pub(crate) fn timeline_text_bytes(&self) -> usize {
        self.window_text_bytes()
    }

    /// Prepends a history page when it fits the window budget.
    ///
    /// Refusing keeps the window and the paging continuation consistent: the
    /// stored continuation still names the current head, so a later attempt
    /// cannot splice an older page across a gap.
    fn prepend_within_window(&mut self, incoming: Vec<TimelineItem>) -> bool {
        let items = self.timeline.len().saturating_add(incoming.len());
        let bytes = self.window_text_bytes() + incoming.iter().map(item_text_bytes).sum::<usize>();
        if items > WINDOW_MAX_ITEMS || bytes > WINDOW_MAX_TEXT_BYTES {
            return false;
        }
        prepend_history(&mut self.timeline, incoming);
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        true
    }

    /// Stops older paging at the memory budget.
    ///
    /// The stored continuation is left untouched: it still names the page
    /// before the current head, so nothing is spliced across a gap. Reopening
    /// the conversation installs a fresh window and continuation.
    fn cap_window(&mut self) {
        self.history.window_capped = true;
        // Older history is now known to be unloaded, so the visible window no
        // longer covers complete history.
        self.baseline_covers_history = false;
        self.history.loading = false;
        self.history.error = None;
        self.bump();
    }

    /// Enforces the window budget after any mutation.
    ///
    /// The oldest items are dropped until the window fits. One item larger than
    /// the byte budget is kept, so a single huge tool result cannot blank the
    /// transcript.
    fn enforce_window(&mut self) {
        let len = self.timeline.len();
        let mut bytes = self.window_text_bytes();
        if len <= WINDOW_MAX_ITEMS && bytes <= WINDOW_MAX_TEXT_BYTES {
            return;
        }
        let mut dropped = 0usize;
        while dropped + 1 < len
            && (len - dropped > WINDOW_MAX_ITEMS || bytes > WINDOW_MAX_TEXT_BYTES)
        {
            bytes = bytes.saturating_sub(item_text_bytes(&self.timeline[dropped]));
            dropped += 1;
        }
        if dropped > 0 {
            self.timeline.drain(0..dropped);
            self.timeline_revision = self.timeline_revision.wrapping_add(1);
        }
        // A trimmed head no longer matches the paging continuation, and a
        // single item above the byte budget blocks every further page, so
        // either way older history stays unavailable until the window is
        // replaced.
        if dropped > 0 || bytes > WINDOW_MAX_TEXT_BYTES {
            self.history.window_capped = true;
            // The head was dropped or cannot advance past a single oversized
            // row: the window no longer covers complete history.
            self.baseline_covers_history = false;
        }
    }

    /// Whether the Host or an accepted/settled submission owns an active turn.
    fn has_confirmed_turn(&self) -> bool {
        self.turn.host_running
            || self.turn.owner.as_ref().is_some_and(|owner| {
                self.sends.iter().any(|send| {
                    &send.id == owner
                        && !send.interrupt_after_send
                        && matches!(send.state, SendState::Accepted | SendState::Settled)
                })
            })
    }

    /// Derive the running state from the submissions this client owns and the
    /// Host's latest report. Nothing assigns this flag directly.
    pub(crate) fn running(&self) -> bool {
        self.has_confirmed_turn() || self.sends.iter().any(|send| send.optimistic)
    }

    /// True once the Host has confirmed or accepted a running turn and the
    /// session is not blocked waiting for the user to answer a pending
    /// approval or question. Excludes unaccepted local optimistic sends.
    fn working(&self) -> bool {
        if !self.has_confirmed_turn() {
            return false;
        }
        let waiting_for_user = self
            .approvals
            .iter()
            .any(|approval| approval_item(approval).actionable)
            || self
                .questions
                .batches
                .iter()
                .any(|batch| batch.answerable && !batch.content_unavailable);
        !waiting_for_user
    }

    /// Derive the authoritative activity phase inputs for the open
    /// conversation.
    ///
    /// Priority is fixed: actionable approvals, then answerable question
    /// batches, then a running turn, then the terminal phase of the last turn.
    /// A conversation that is not ready or not open has no activity, and a
    /// session that never ran a turn in this lifecycle stays historically idle.
    pub(crate) fn activity_inputs(&self) -> Option<ActivityInputs> {
        if self.session.is_none() || self.status != LoadStatus::Ready {
            return None;
        }
        let pending_approvals = self
            .approvals
            .iter()
            .filter(|approval| approval_item(approval).actionable)
            .count();
        if pending_approvals > 0 {
            return Some(ActivityInputs {
                phase: SessionActivityPhase::AwaitingApproval,
                pending_count: pending_approvals.try_into().unwrap_or(u32::MAX),
            });
        }
        let pending_questions = self
            .questions
            .batches
            .iter()
            .filter(|batch| batch.answerable && !batch.content_unavailable)
            .count();
        if pending_questions > 0 {
            return Some(ActivityInputs {
                phase: SessionActivityPhase::AwaitingQuestion,
                pending_count: pending_questions.try_into().unwrap_or(u32::MAX),
            });
        }
        if self.running() {
            return Some(ActivityInputs {
                phase: SessionActivityPhase::Running,
                pending_count: 0,
            });
        }
        match self.last_turn_phase {
            Some(SessionActivityPhase::Failed) => Some(ActivityInputs {
                phase: SessionActivityPhase::Failed,
                pending_count: 0,
            }),
            Some(SessionActivityPhase::Completed) => Some(ActivityInputs {
                phase: SessionActivityPhase::Completed,
                pending_count: 0,
            }),
            _ => None,
        }
    }

    fn send_index(&self, id: &str) -> Option<usize> {
        self.sends.iter().position(|send| send.id == id)
    }

    fn newest_send(&self) -> Option<&Send> {
        self.sends.iter().max_by_key(|send| send.sequence)
    }

    /// Only the newest submission may revise the session-wide banner.
    fn is_newest_submission(&self, id: &str) -> bool {
        self.newest_send().is_some_and(|send| send.id == id)
    }

    /// Only the newest turn-starting submission may own the turn.
    fn is_newest_turn_send(&self, id: &str) -> bool {
        self.sends
            .iter()
            .filter(|send| send.delivery != AppDeliveryChoice::Queue)
            .max_by_key(|send| send.sequence)
            .is_some_and(|send| send.id == id)
    }

    /// Give the running turn to one submission. An older submission never
    /// takes the turn from a newer one, and a submission starts at most one.
    fn claim_turn(&mut self, index: usize) {
        let send = &self.sends[index];
        if send.owns_turn
            || send.delivery == AppDeliveryChoice::Queue
            || send.interrupt_after_send
            || !matches!(send.state, SendState::Accepted | SendState::Settled)
        {
            return;
        }
        let id = send.id.clone();
        if !self.is_newest_turn_send(&id) {
            return;
        }
        self.sends[index].owns_turn = true;
        self.turn.owner = Some(id);
    }

    /// The Host reports no turn. The attributed turn is over, but a pending
    /// optimistic submission may still start the next one.
    fn clear_turn(&mut self) {
        self.turn = Turn::default();
    }

    /// End the executing turn together with every local anticipation of it.
    fn end_turn(&mut self) {
        self.clear_turn();
        for send in &mut self.sends {
            send.optimistic = false;
        }
        if let Some(queue) = self.queue.as_mut() {
            queue.running = false;
        }
    }

    /// The Host committed this submission's user message. The submission left
    /// the in-flight set even though its control receipt may still arrive.
    fn settle_send(&mut self, client_id: &str) {
        let Some(index) = self.send_index(client_id) else {
            return;
        };
        let terminal = matches!(
            self.sends[index].state,
            SendState::Failed | SendState::Rejected
        );
        if self.sends[index].state == SendState::Queued {
            self.sends[index].state = SendState::Settled;
        }
        self.sends[index].optimistic = false;
        self.sends[index].outcome_unknown = false;
        if !terminal {
            self.claim_turn(index);
        }
    }

    /// Unified connection presentation for the open conversation.
    ///
    /// The transport layer is shared app-wide; only the content-alignment
    /// layer (`Syncing`) is specific to this page. A cached history window is
    /// not alignment: `complete` is false only until the first authoritative
    /// history baseline installs.
    pub(crate) fn connection_presentation(
        &self,
    ) -> crate::app_state::snapshot::SessionConnectionPresentation {
        use crate::app_state::snapshot::SessionConnectionPresentation as Presentation;
        match self.availability {
            ConversationAvailability::Live
                if !self.history_aligned
                    && self.history_availability != HistoryAvailability::Unavailable =>
            {
                Presentation::Syncing
            }
            ConversationAvailability::Live => Presentation::Healthy { agent_count: None },
            ConversationAvailability::Reconnecting if self.reconnecting_with_live_transport => {
                Presentation::Syncing
            }
            ConversationAvailability::Reconnecting => Presentation::Reconnecting,
            ConversationAvailability::HostOffline => Presentation::HostOffline {
                cached: self.history.cached,
            },
            ConversationAvailability::AgentOffline => Presentation::AgentOffline {
                name: self.agent_name.clone(),
            },
            ConversationAvailability::SessionDeleted => Presentation::Terminal {
                code: "session_deleted".into(),
            },
            ConversationAvailability::Unavailable => Presentation::Terminal {
                code: self
                    .error
                    .as_ref()
                    .map_or("unavailable", |error| error.code.as_str())
                    .to_owned(),
            },
        }
    }

    /// O(1) check used by live delta handling without cloning the transcript.
    pub(crate) fn has_queued_items(&self) -> bool {
        self.queue
            .as_ref()
            .is_some_and(|queue| !queue.items.is_empty())
    }

    /// Cheap projection for session-list live status, avoiding a full
    /// `ConversationSnapshot` clone on live events and send/recovery paths.
    /// Returns `(running, needs_confirmation, queued_prompts)`.
    pub(crate) fn live_session_status(&self) -> (bool, bool, Option<u32>) {
        let running = self.availability == ConversationAvailability::Live && self.running();
        let needs_confirmation = self.approvals.iter().any(|approval| {
            approval
                .state
                .eq_ignore_ascii_case("APPROVAL_STATE_PENDING")
        }) || self.questions.batches.iter().any(|batch| batch.answerable);
        let queued_prompts = self.queue.as_ref().map(|queue| queue.items.len() as u32);
        (running, needs_confirmation, queued_prompts)
    }

    pub(crate) fn snapshot(&self) -> ConversationSnapshot {
        #[cfg(test)]
        self.snapshot_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let projection = CapabilityProjection::from_session(self.capabilities.as_ref());
        let is_live = self.availability == ConversationAvailability::Live;
        let running = is_live && self.running();
        let working = is_live && self.working();
        let mut composer: ComposerCapabilities = projection.composer(running);
        composer.interrupting = self.interrupting;
        composer.can_reconnect =
            !is_live && self.availability != ConversationAvailability::SessionDeleted;
        if !is_live {
            composer.can_send = false;
            composer.can_select_model = false;
            composer.can_interrupt = false;
        } else if self.interrupting {
            composer.can_interrupt = false;
        }
        let mut history = self.history.clone();
        // The request slot, not `history.loading`, owns single-flight: a
        // transient HistoryUnavailable/mark_unavailable may clear the spinner
        // while the read is still on the wire, and the affordance must stay
        // hidden until that read resolves so a second tap cannot drop its page.
        history.can_load_older = is_live
            && history.has_more
            && !history.loading
            && !history.window_capped
            && self.older_history_request.is_none();
        let delivery = projection.delivery_selection(
            running,
            self.selected_delivery,
            self.default_running_delivery,
        );
        let can_fork = self.session.is_some() && composer.can_fork;
        ConversationSnapshot {
            revision: self.revision,
            generation: self.open_generation,
            session: self.session.clone(),
            status: self.status,
            error: self.error.clone(),
            availability: self.availability,
            connection_presentation: self.connection_presentation(),
            agent_name: self.agent_name.clone(),
            agent_origin: self.agent_origin.clone(),
            title: self.display.title.clone(),
            workspace_name: self.display.workspace_name.clone(),
            is_multi_agent: self.display.is_multi_agent,
            can_fork,
            running,
            working,
            timeline: self.timeline.clone(),
            preview: self.preview.clone(),
            draft: self.draft.clone(),
            draft_cursor_utf16: self.draft_cursor_utf16,
            completion: self.completion.clone(),
            draft_local_uploads: self.draft_local_uploads.clone(),
            remaining_image_slots: {
                let used = self
                    .draft_local_uploads
                    .iter()
                    .filter(|upload| {
                        upload.kind.is_image()
                            || crate::api::is_image_media_type(&upload.media_type)
                    })
                    .count();
                crate::api::MAX_ATTACHMENT_IMAGES.saturating_sub(used) as u32
            },
            draft_remote_refs: self.draft_remote_refs.clone(),
            draft_inline_tokens: self
                .draft
                .as_deref()
                .map(|draft| {
                    crate::app_state::stores::completion::recognized_inline_tokens(
                        draft,
                        &self.completion_catalog,
                        self.completion.as_ref(),
                    )
                })
                .unwrap_or_default(),
            composer,
            delivery,
            queue: self.queue.clone(),
            queue_status: self.queue_status,
            queue_error: self.queue_error.clone(),
            approvals: self.approvals.iter().map(approval_item).collect(),
            approvals_loaded: self.approvals_loaded,
            questions: questions_view(&self.questions),
            command: self.command.clone(),
            quota: self.quota,
            history,
            watch: self.watch.clone(),
            wait: self.wait.clone(),
            activity: self.activity.clone(),
            next_attention_session: self.display.next_attention_session.clone(),
        }
    }

    pub(crate) fn session(&self) -> Option<&SessionRef> {
        self.session.as_ref()
    }

    /// Fill verified local paths into committed attachment blocks.
    ///
    /// The persistent attachment cache is the only source of those paths: a
    /// block carries the stable content key, and Core joins the verified copy
    /// before the shell sees the snapshot, so an inline image renders on the
    /// first frame after a relaunch or history refresh. Returns true when a
    /// block changed, which republishes the conversation.
    #[cfg(test)]
    pub(crate) fn hydrate_attachment_paths(
        &mut self,
        session: &SessionRef,
        resolve: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        self.hydrate_attachment_paths_uncached(session, resolve)
    }

    /// Whether a gated hydration pass must run for `session`. O(1): true only
    /// when the attachment store revision, transcript revision or open
    /// conversation changed since the last pass.
    pub(crate) fn needs_attachment_hydration(
        &self,
        session: &SessionRef,
        attachments_revision: u64,
    ) -> bool {
        self.session.as_ref() == Some(session)
            && self.hydrated_attachment_key
                != Some((
                    attachments_revision,
                    self.timeline_revision,
                    self.open_generation,
                ))
    }

    /// Gated hydration used by the per-mutation reconciler: unchanged
    /// attachment store and transcript cost one key comparison, while any
    /// change still walks and publishes in the same transition.
    pub(crate) fn hydrate_attachment_paths_gated(
        &mut self,
        session: &SessionRef,
        attachments_revision: u64,
        resolve: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        if self.session.as_ref() != Some(session) {
            return false;
        }
        let key = (
            attachments_revision,
            self.timeline_revision,
            self.open_generation,
        );
        if self.hydrated_attachment_key == Some(key) {
            return false;
        }
        let changed = self.hydrate_attachment_paths_uncached(session, resolve);
        self.hydrated_attachment_key = Some(key);
        changed
    }

    fn hydrate_attachment_paths_uncached(
        &mut self,
        session: &SessionRef,
        resolve: &dyn Fn(&str) -> Option<String>,
    ) -> bool {
        if self.session.as_ref() != Some(session) {
            return false;
        }
        #[cfg(test)]
        self.hydration_item_visits
            .fetch_add(self.timeline.len(), std::sync::atomic::Ordering::SeqCst);
        let mut changed = false;
        for item in &mut self.timeline {
            for block in &mut item.blocks {
                match &mut block.payload {
                    crate::app_state::snapshot::BlockPayload::Attachment {
                        cache_key,
                        reference,
                        local_path,
                        ..
                    } => {
                        let key = super::attachments::stable_attachment_key(cache_key, reference);
                        let hydrated = resolve(&key);
                        if *local_path != hydrated {
                            *local_path = hydrated;
                            changed = true;
                        }
                    }
                    crate::app_state::snapshot::BlockPayload::Tool { attachments, .. } => {
                        for attachment in attachments.iter_mut() {
                            let key = super::attachments::stable_attachment_key(
                                &attachment.cache_key,
                                &attachment.reference,
                            );
                            let hydrated = resolve(&key);
                            if attachment.local_path != hydrated {
                                attachment.local_path = hydrated;
                                changed = true;
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if changed {
            self.bump();
        }
        changed
    }

    pub(crate) fn generation(&self) -> u64 {
        self.open_generation
    }

    pub(crate) fn is_current(&self, generation: u64, session: &SessionRef) -> bool {
        self.open_generation == generation && self.session.as_ref() == Some(session)
    }

    pub(crate) fn capabilities(&self) -> Option<&SessionCapabilities> {
        self.capabilities.as_ref()
    }

    /// Display name of the owning Agent, when known.
    pub(crate) fn agent_name(&self) -> Option<&str> {
        self.agent_name.as_deref()
    }

    /// Current activity projection for the open conversation.
    #[cfg(test)]
    pub(crate) fn activity(&self) -> Option<&ActivityProjection> {
        self.activity.as_ref()
    }

    /// Replace the activity projection, bumping the revision only on change.
    pub(crate) fn set_activity(&mut self, next: Option<ActivityProjection>) -> bool {
        if self.activity == next {
            return false;
        }
        self.activity = next;
        self.bump();
        true
    }

    pub(crate) fn has_in_flight_send(&self, client_id: &str) -> bool {
        self.send_index(client_id)
            .is_some_and(|index| self.sends[index].state == SendState::Queued)
    }

    /// Whether a control receipt can still settle this submission. A submission
    /// whose user message was committed live is already `Settled` and has
    /// handed ownership of the turn to the Host, but its receipt still owns the
    /// command banner and any deferred interrupt. Only a locally failed or
    /// rejected entry is final.
    pub(crate) fn accepts_send_receipt(&self, client_id: &str) -> bool {
        self.send_index(client_id).is_some_and(|index| {
            !matches!(
                self.sends[index].state,
                SendState::Failed | SendState::Rejected
            )
        })
    }

    /// Converge a command-lane failure after the live event lane has already
    /// committed this submission.
    ///
    /// The Host committed the submission (the live commit is the proof), so a
    /// transport error or timeout on the send RPC is not a send failure: the
    /// tracked send is already `Settled`, and the deferred interrupt still
    /// belongs to the proof. Returns `true` when the live proof exists; the
    /// caller runs [`Self::claim_deferred_interrupt`] in the same transition so
    /// the proof and any armed stop claim are atomic. Returns `false` when the
    /// submission is genuinely still unconfirmed so the caller reports the
    /// original failure.
    /// Settle a hydrated send row whose submission was already proved by a
    /// carried live-commit proof (the receipt may time out/fail afterwards).
    /// The carried stop itself stays responsible for any interrupt dispatch.
    pub(crate) fn converge_send_from_carried_proof(&mut self, client_id: &str) -> bool {
        let proved = self
            .carried_deferred_stops
            .iter()
            .any(|carried| carried.client_id == client_id && carried.live_committed);
        if !proved {
            return false;
        }
        let Some(index) = self.send_index(client_id) else {
            return false;
        };
        if !matches!(
            self.sends[index].state,
            SendState::Settled | SendState::Accepted
        ) {
            self.sends[index].state = SendState::Settled;
        }
        self.sends[index].receipt_pending = false;
        self.sends[index].optimistic = false;
        self.sends[index].outcome_unknown = false;
        self.claim_turn(index);
        self.bump();
        true
    }

    pub(crate) fn converge_send_after_live_commit(&mut self, client_id: &str) -> bool {
        if let Some(index) = self.send_index(client_id) {
            if !matches!(
                self.sends[index].state,
                SendState::Settled | SendState::Accepted
            ) {
                return false;
            }
            let operation_id = self.sends[index].operation_id.clone();
            let delivery = Some(self.sends[index].delivery);
            self.sends[index].optimistic = false;
            self.sends[index].receipt_pending = false;
            // Only the newest submission may revise the session-wide banner. A
            // late failure for an older send must not overwrite a newer outcome.
            if self.is_newest_submission(client_id)
                && self.command.status == AppCommandStatus::Submitted
            {
                self.command = AppCommandView {
                    status: AppCommandStatus::Settled,
                    command_id: self.command.command_id.clone(),
                    request_id: operation_id.or_else(|| self.command.request_id.clone()),
                    message_id: self.command.message_id.clone(),
                    delivery: delivery.or(self.command.delivery),
                    error: None,
                    reply_error: None,
                };
            }
            self.bump();
            return true;
        }
        // A conversation switched away and reopened no longer has the
        // transient send row; converge when a live commit proved the carried
        // submission on this session.
        self.session.as_ref().is_some_and(|session| {
            self.carried_deferred_stops.iter().any(|carried| {
                carried.session == *session
                    && carried.client_id == client_id
                    && carried.live_committed
            })
        })
    }

    /// Settle a tracked send because a recovery follow-up proved its reply
    /// committed, even when the command receipt itself was not accepted.
    ///
    /// A receipt that is still unknown leaves the row queued. The canonical
    /// reply is independent proof that the send committed, so the row, turn and
    /// command banner converge here. Returns `true` when the row was still
    /// waiting on that proof.
    pub(crate) fn settle_send_from_committed_reply(&mut self, operation_id: &str) -> bool {
        let Some(index) = self.sends.iter().position(|send| {
            send.operation_id.as_deref() == Some(operation_id)
                && !matches!(send.state, SendState::Failed | SendState::Rejected)
        }) else {
            return false;
        };
        let awaiting_proof = !matches!(
            self.sends[index].state,
            SendState::Settled | SendState::Accepted
        ) || self.sends[index].receipt_pending;
        self.sends[index].state = SendState::Settled;
        self.sends[index].optimistic = false;
        self.sends[index].receipt_pending = false;
        self.sends[index].outcome_unknown = false;
        if !awaiting_proof {
            return false;
        }
        let client_id = self.sends[index].id.clone();
        let delivery = Some(self.sends[index].delivery);
        self.claim_turn(index);
        if self.is_newest_submission(&client_id) && self.command.status != AppCommandStatus::Settled
        {
            self.command = AppCommandView {
                status: AppCommandStatus::Settled,
                command_id: self.command.command_id.clone(),
                request_id: self
                    .command
                    .request_id
                    .clone()
                    .or_else(|| Some(operation_id.to_owned())),
                message_id: self.command.message_id.clone(),
                delivery: delivery.or(self.command.delivery),
                error: None,
                reply_error: self.command.reply_error.clone(),
            };
        }
        self.bump();
        true
    }

    pub(crate) fn open(&mut self, session: &SessionRef) {
        // Preserve a stop armed on an in-flight send of the conversation being
        // left behind: `sends` is about to be cleared, and the send proof that
        // arrives later must still reach the submitting session.
        self.carry_deferred_stops();
        self.open_generation = self.open_generation.wrapping_add(1);
        self.session = Some(session.clone());
        self.status = LoadStatus::Loading;
        self.error = None;
        self.availability = ConversationAvailability::Live;
        self.agent_name = None;
        self.agent_origin = None;
        self.display = ConversationDisplay::default();
        self.capabilities = None;
        self.turn = Turn::default();
        self.sends.clear();
        self.interrupting = false;
        self.selected_delivery = None;
        self.timeline.clear();
        self.preview = LivePreview::default();
        self.draft = None;
        self.completion = None;
        self.completion_catalog.clear();
        self.completion_can_browse_host = false;
        self.draft_local_uploads.clear();
        self.draft_cursor_utf16 = None;
        self.draft_remote_refs.clear();
        self.pending_sent_uploads.clear();
        self.queue = None;
        self.queue_status = LoadStatus::Idle;
        self.queue_error = None;
        self.queue_fence.invalidate();
        self.queue_read_epoch = self.queue_read_epoch.wrapping_add(1);
        self.queue_pending_mutations.clear();
        self.queue_mutation_base = None;
        self.approvals.clear();
        self.approvals_loaded = false;
        self.questions = QuestionView::loading();
        self.resolved_approvals.clear();
        self.resolved_questions.clear();
        self.command = AppCommandView::default();
        self.command_owner_kind = CommandOwnerKind::None;
        self.quota = None;
        self.history = HistoryView::default();
        self.history_continuation = None;
        self.history_projection = None;
        self.older_history_request = None;
        self.history_availability = HistoryAvailability::Available;
        self.history_aligned = false;
        self.baseline_established = false;
        self.baseline_covers_history = false;
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.hydrated_attachment_key = None;
        self.display_reconcile_key = None;
        self.reconnecting_with_live_transport = false;
        self.watch = WatchView {
            live: true,
            ended: false,
            reconnecting: false,
        };
        self.wait = WaitView::default();
        self.paused = false;
        self.activity = None;
        self.last_turn_phase = None;
        self.bump();
    }

    fn stop_live_execution(&mut self) {
        self.watch.live = false;
        self.watch.reconnecting = false;
        self.end_turn();
        self.interrupting = false;
    }

    pub(crate) fn open_failed(&mut self, error: AppError) {
        self.paused = false;
        self.status = LoadStatus::Failed;
        self.error = Some(error.clone());
        self.availability = availability_for_error(&error);
        self.stop_live_execution();
        self.bump();
    }

    /// Record the Agent display name without changing reachability.
    pub(crate) fn set_agent_name(&mut self, name: Option<String>) {
        let name = name.filter(|name| !name.trim().is_empty());
        if self.agent_name != name {
            self.agent_name = name;
            self.bump();
        }
    }

    /// Record the Agent product key without changing reachability.
    pub(crate) fn set_agent_origin(&mut self, origin: Option<String>) {
        let origin = origin.filter(|origin| !origin.trim().is_empty());
        if self.agent_origin != origin {
            self.agent_origin = origin;
            self.bump();
        }
    }

    /// Replace the cross-store display evidence resolved for this conversation.
    ///
    /// Bumps only when the projected display actually changes, so an unrelated
    /// transition never republishes the timeline.
    pub(crate) fn set_display(&mut self, display: ConversationDisplay) {
        if self.display != display {
            self.display = display;
            self.bump();
        }
    }

    /// Whether the reconciled display for `key` is still valid.
    pub(crate) fn display_reconcile_is_current(
        &self,
        key: &(u64, u64, u64, Option<SessionRef>),
    ) -> bool {
        self.display_reconcile_key.as_ref() == Some(key)
    }

    /// Store the reconciled display together with the input revisions it was
    /// derived from. Updating the cache key alone never bumps the revision.
    pub(crate) fn set_display_reconciled(
        &mut self,
        display: ConversationDisplay,
        key: (u64, u64, u64, Option<SessionRef>),
    ) {
        let changed = self.display != display;
        self.display = display;
        self.display_reconcile_key = Some(key);
        if changed {
            self.bump();
        }
    }

    /// Forget the reconciled display cache when no session is open.
    pub(crate) fn clear_display_reconcile_key(&mut self) {
        self.display_reconcile_key = None;
    }

    /// Project a terminal availability transition while keeping any cached
    /// transcript visible.
    pub(crate) fn mark_unavailable(
        &mut self,
        availability: ConversationAvailability,
        error: AppError,
    ) {
        self.paused = false;
        self.availability = availability;
        self.error = Some(error.clone());
        self.stop_live_execution();
        if self.timeline.is_empty() && self.status == LoadStatus::Loading {
            self.status = LoadStatus::Failed;
            self.history.loading = false;
            self.history.error = Some(error);
        } else if !self.timeline.is_empty() {
            self.status = LoadStatus::Ready;
            if self.timeline.iter().any(|item| !is_optimistic(item)) {
                self.history.cached = true;
            }
            self.history.loading = false;
        }
        self.bump();
    }

    pub(crate) fn mark_ready(&mut self) {
        // A live message or another event cannot supply the missing history
        // baseline. Only `apply_history_snapshot`/`apply_cached_history` clear
        // the failure flag before a ready transition is allowed.
        if self.history_availability == HistoryAvailability::Unavailable {
            return;
        }
        if self.status != LoadStatus::Ready {
            self.status = LoadStatus::Ready;
            self.error = None;
            self.bump();
        }
    }

    pub(crate) fn apply_capabilities(
        &mut self,
        capabilities: Option<SessionCapabilities>,
        running: bool,
    ) {
        let changed = self.capabilities != capabilities || self.running() != running;
        self.capabilities = capabilities;
        if running {
            self.turn.host_running = true;
        } else {
            self.clear_turn();
        }
        if changed {
            self.bump();
        }
    }

    /// Update only the session capabilities without touching live turn state.
    ///
    /// Used when an asynchronous capability fetch settles after observation or
    /// local user activity has already started.
    pub(crate) fn update_capabilities(&mut self, capabilities: Option<SessionCapabilities>) {
        if self.capabilities != capabilities {
            self.capabilities = capabilities;
            self.bump();
        }
    }

    /// Project the persisted composer draft for the open session.
    pub(crate) fn set_draft(&mut self, text: Option<String>) {
        let text = text.filter(|text| !text.is_empty());
        if self.draft != text {
            self.draft = text;
            self.bump();
        }
    }

    pub(crate) fn clear_draft(&mut self) {
        // Clearing the composer also closes any completion popup overlaid on
        // it; a popup left open for cleared text would describe a draft that
        // no longer exists.
        let dismissed = self.completion.take().is_some();
        self.set_draft(None);
        if dismissed {
            self.bump();
        }
    }

    // -----------------------------------------------------------------
    // Unified `/` and `@` completion
    // -----------------------------------------------------------------

    /// Begin or refresh the completion popup for one cursor position.
    ///
    /// `catalog` is the owning Agent's `/` catalog; `items` carries the current
    /// remote search results for an already-open `@` popup. The draft projects
    /// the submitted text so a failed `SaveDraft` never loses what the user
    /// typed.
    pub(crate) fn update_composer(
        &mut self,
        text: String,
        cursor_utf16: u32,
        catalog: &[AppCompletionItem],
        can_browse_host: bool,
        status: AppCompletionStatus,
        at_items: Vec<AppCompletionItem>,
    ) {
        let changed_draft = self.draft.as_deref() != Some(text.as_str());
        self.draft = if text.is_empty() {
            None
        } else {
            Some(text.clone())
        };
        if changed_draft {
            self.draft_cursor_utf16 = None;
        }
        self.completion_can_browse_host = can_browse_host;
        let Some(detected) = detect_trigger(&text, cursor_utf16) else {
            let dismissed = self.completion.take().is_some();
            if changed_draft || dismissed {
                self.bump();
            }
            return;
        };
        let items = match detected.kind {
            AppCompletionTrigger::Slash => filter_slash_items(catalog, &detected.query),
            AppCompletionTrigger::At => at_items,
        };
        self.completion = Some(completion_snapshot(
            &detected,
            items,
            can_browse_host,
            status,
        ));
        self.bump();
    }

    /// Replace the items of the open `@` popup with fresh search results.
    ///
    /// The popup is only updated while its trigger and query still match, so a
    /// late workspace search cannot reopen a popup the user dismissed.
    pub(crate) fn apply_completion_items(
        &mut self,
        trigger: AppCompletionTrigger,
        query: &str,
        items: Vec<AppCompletionItem>,
        status: AppCompletionStatus,
    ) -> bool {
        let Some(completion) = self.completion.as_mut() else {
            return false;
        };
        if completion.trigger != trigger || completion.query != query {
            return false;
        }
        if completion.items == items && completion.status == status {
            return false;
        }
        completion.items = items;
        completion.status = status;
        self.bump();
        true
    }

    pub(crate) fn dismiss_completion(&mut self) -> bool {
        if self.completion.take().is_none() {
            return false;
        }
        self.bump();
        true
    }

    /// Whether the open completion popup still belongs to the in-flight probe
    /// for `expected_draft` with `(trigger, query)`.
    ///
    /// A capability/search answer only describes the popup that requested it.
    /// If the draft moved on (commit, clear, restore, mention insertion) or the
    /// popup was dismissed, the late answer is stale and must not rewrite the
    /// composer or reopen the popup.
    pub(crate) fn completion_probe_matches(
        &self,
        expected_draft: &str,
        trigger: AppCompletionTrigger,
        query: &str,
    ) -> bool {
        let expected = (!expected_draft.is_empty()).then_some(expected_draft);
        self.draft.as_deref() == expected
            && self.completion.as_ref().is_some_and(|completion| {
                completion.trigger == trigger && completion.query == query
            })
    }

    /// Refresh the still-open `@` popup from a late capability answer.
    ///
    /// Unlike [`Self::update_composer`] this never writes the draft and never
    /// creates a popup: it only updates the browse capability and the popup's
    /// status/items when the exact probed draft and popup are still current.
    /// Returns true when the probed popup is still open (so the caller may
    /// continue with a workspace search); false when the answer is stale.
    pub(crate) fn refresh_completion_probe(
        &mut self,
        expected_draft: &str,
        trigger: AppCompletionTrigger,
        query: &str,
        can_browse_host: bool,
        items: Vec<AppCompletionItem>,
        status: AppCompletionStatus,
    ) -> bool {
        if !self.completion_probe_matches(expected_draft, trigger, query) {
            return false;
        }
        let mut changed = false;
        if self.completion_can_browse_host != can_browse_host {
            self.completion_can_browse_host = can_browse_host;
            changed = true;
        }
        if let Some(completion) = self.completion.as_mut() {
            if completion.items != items || completion.status != status {
                completion.items = items;
                completion.status = status;
                changed = true;
            }
        }
        if changed {
            self.bump();
        }
        true
    }

    /// Replace the cached `/` catalog and refresh an open `/` popup.
    pub(crate) fn set_completion_catalog(&mut self, catalog: Vec<AppCompletionItem>) {
        self.completion_catalog = catalog;
        if let Some(completion) = self.completion.as_mut() {
            if completion.trigger == AppCompletionTrigger::Slash {
                completion.items = filter_slash_items(&self.completion_catalog, &completion.query);
            }
        }
        self.bump();
    }

    pub(crate) fn completion_catalog(&self) -> &[AppCompletionItem] {
        &self.completion_catalog
    }

    /// The last Host capability answer projected for the open Agent catalog.
    ///
    /// A non-`@` composer update reuses it instead of issuing another Host
    /// round trip, so the capability probe runs only when a popup can browse.
    pub(crate) fn can_browse_host(&self) -> bool {
        self.completion_can_browse_host
    }

    /// Currently projected `@` completion items, if an `@` popup is open.
    pub(crate) fn current_at_items(&self) -> Vec<AppCompletionItem> {
        self.completion
            .as_ref()
            .filter(|completion| completion.trigger == AppCompletionTrigger::At)
            .map(|completion| completion.items.clone())
            .unwrap_or_default()
    }

    /// Commit one completion item and project its draft transition.
    ///
    /// Returns the instant command to dispatch, if any. The popup is dismissed
    /// on every commit.
    pub(crate) fn commit_completion(
        &mut self,
        item_id: &str,
        _host_name: &str,
    ) -> Option<CompletionCommit> {
        let completion = self.completion.take()?;
        let item = completion
            .items
            .iter()
            .find(|item| item.id == item_id)?
            .clone();
        let draft = self.draft.clone().unwrap_or_default();
        let commit = commit_item(&completion, &item, &draft);
        match &commit {
            Some(CompletionCommit::Skill { draft: next, .. }) => {
                self.draft = projected_draft(next);
                self.draft_cursor_utf16 =
                    Some(next.chars().map(char::len_utf16).sum::<usize>() as u32);
            }
            Some(CompletionCommit::CommandArgs { draft: next, .. }) => {
                self.draft = Some(next.clone());
                self.draft_cursor_utf16 =
                    Some(next.chars().map(char::len_utf16).sum::<usize>() as u32);
            }
            Some(CompletionCommit::Instant { draft: next, .. }) => {
                self.draft = projected_draft(next);
                self.draft_cursor_utf16 =
                    Some(next.chars().map(char::len_utf16).sum::<usize>() as u32);
            }
            Some(CompletionCommit::RemoteRef {
                draft: next,
                cursor_utf16,
            })
            | Some(CompletionCommit::DrillDirectory {
                draft: next,
                cursor_utf16,
            }) => {
                self.draft = projected_draft(next);
                self.draft_cursor_utf16 = Some(*cursor_utf16);
            }
            None => {}
        }
        self.bump();
        commit
    }

    // -----------------------------------------------------------------
    // Draft attachments
    // -----------------------------------------------------------------

    /// Stage one shell-copied local attachment on the draft.
    ///
    /// Re-staging the same staging path replaces the previous row so a retried
    /// picker gesture never duplicates a chip.
    pub(crate) fn stage_local_upload(
        &mut self,
        staging_path: String,
        name: String,
        media_type: String,
        size_bytes: u64,
        kind: AppDraftLocalUploadKind,
        thumbnail_path: Option<String>,
    ) -> Result<(), AppError> {
        let existing = self
            .draft_local_uploads
            .iter()
            .position(|upload| upload.staging_path == staging_path);
        let remaining: Vec<AppDraftLocalUpload> = self
            .draft_local_uploads
            .iter()
            .filter(|upload| Some(&upload.staging_path) != Some(&staging_path))
            .cloned()
            .collect();
        self.upload_counter += 1;
        let mut candidate = AppDraftLocalUpload {
            id: format!("upload-{}", self.upload_counter),
            name,
            media_type,
            size_bytes,
            kind,
            staging_path,
            thumbnail_path,
            upload_state: AppDraftUploadState::Staged,
            error: None,
        };
        validate_staged_upload(&remaining, &candidate)?;
        // Re-staging keeps the original row identity so an open preview sheet
        // bound to the id does not jump to a different item.
        if let Some(index) = existing {
            candidate.id = self.draft_local_uploads[index].id.clone();
        }
        self.draft_local_uploads = remaining;
        self.draft_local_uploads.push(candidate);
        self.bump();
        Ok(())
    }

    /// Remove one draft attachment or remote reference by id.
    #[cfg(test)]
    pub(crate) fn remove_draft_item(&mut self, id: &str) -> bool {
        self.remove_draft_item_with_uploads(id).0
    }

    /// Remove one draft chip and return the local uploads that were detached
    /// from the draft (their staged bytes may now be released once no durable
    /// outbox entry references them).
    pub(crate) fn remove_draft_item_with_uploads(
        &mut self,
        id: &str,
    ) -> (bool, Vec<AppDraftLocalUpload>) {
        let mut removed_uploads = Vec::new();
        self.draft_local_uploads.retain(|upload| {
            if upload.id == id {
                removed_uploads.push(upload.clone());
                false
            } else {
                true
            }
        });
        let before_refs = self.draft_remote_refs.len();
        self.draft_remote_refs
            .retain(|remote_ref| remote_ref.id != id);
        let removed = !removed_uploads.is_empty() || before_refs != self.draft_remote_refs.len();
        if removed {
            self.bump();
        }
        (removed, removed_uploads)
    }

    /// Append remote references selected in the browser picker.
    #[cfg(test)]
    pub(crate) fn apply_remote_refs(&mut self, refs: Vec<AppDraftRemoteRef>) -> usize {
        let appended = merge_remote_refs(&mut self.draft_remote_refs, refs);
        if appended > 0 {
            self.bump();
        }
        appended
    }

    /// Apply remote browser selections according to the entry context:
    /// when an `@` completion popup is open ("Browse <Host>..."), replace the
    /// `@query` span inline with `@path ` mentions and dismiss the popup;
    /// otherwise append attachment cards to `draft_remote_refs`.
    pub(crate) fn apply_remote_browser_refs(&mut self, refs: Vec<AppDraftRemoteRef>) -> bool {
        let is_at_completion = self
            .completion
            .as_ref()
            .is_some_and(|completion| completion.trigger == AppCompletionTrigger::At);
        if is_at_completion {
            let Some(completion) = self.completion.take() else {
                return false;
            };
            let draft = self.draft.clone().unwrap_or_default();
            let mentions: Vec<String> = refs
                .iter()
                .map(|reference| {
                    let base = if !reference.display_path.trim().is_empty() {
                        reference.display_path.trim()
                    } else {
                        reference.full_path.trim()
                    };
                    let display = if reference.kind
                        == crate::app_state::snapshot::AppRemoteEntryKind::Directory
                        && !base.ends_with('/')
                    {
                        format!("{base}/")
                    } else {
                        base.to_owned()
                    };
                    if display.chars().any(char::is_whitespace) {
                        format!("@\"{display}\"")
                    } else {
                        format!("@{display}")
                    }
                })
                .collect();
            if !mentions.is_empty() {
                let replacement = format!("{} ", mentions.join(" "));
                if let Some(next) = crate::app_state::stores::completion::replace_utf16(
                    &draft,
                    completion.replace_start_utf16,
                    completion.replace_end_utf16,
                    &replacement,
                ) {
                    self.draft = projected_draft(&next);
                    self.draft_cursor_utf16 = Some(
                        completion.replace_start_utf16
                            + replacement.chars().map(char::len_utf16).sum::<usize>() as u32,
                    );
                }
            }
            self.bump();
            return true;
        }
        // Opened from `+` -> Host Files: the browser's selection is the
        // authoritative remote reference set for this draft, so unchecking
        // previously attached items removes them cleanly.
        let mut replaced = Vec::new();
        merge_remote_refs(&mut replaced, refs);
        if self.draft_remote_refs == replaced {
            return false;
        }
        self.draft_remote_refs = replaced;
        self.bump();
        true
    }

    /// Project one attachment's upload progress.
    #[cfg(test)]
    pub(crate) fn set_upload_state(
        &mut self,
        id: &str,
        state: AppDraftUploadState,
        error: Option<String>,
    ) -> bool {
        let Some(upload) = self
            .draft_local_uploads
            .iter_mut()
            .find(|upload| upload.id == id)
        else {
            return false;
        };
        if upload.upload_state == state && upload.error == error {
            return false;
        }
        upload.upload_state = state;
        upload.error = error;
        self.bump();
        true
    }

    /// Snapshot the draft payload for one submission.
    pub(crate) fn draft_attachments(&self) -> SendAttachments {
        SendAttachments {
            local_uploads: self.draft_local_uploads.clone(),
            remote_refs: self.draft_remote_refs.clone(),
        }
    }

    /// Retain one submission's attachment payload so a retry resubmits it.
    pub(crate) fn set_send_attachments(&mut self, id: &str, attachments: SendAttachments) {
        if let Some(index) = self.send_index(id) {
            self.sends[index].attachments = attachments;
        }
    }

    /// Retained payload of one submission, when it carried attachments.
    pub(crate) fn send_attachments(&self, id: &str) -> Option<SendAttachments> {
        self.sends
            .iter()
            .find(|send| send.id == id)
            .map(|send| send.attachments.clone())
            .filter(|attachments| !attachments.is_empty())
    }

    /// Take and clear the retained payload of an accepted submission so its
    /// staging files can be deleted without touching any newer composer draft.
    pub(crate) fn take_send_attachments(&mut self, id: &str) -> SendAttachments {
        self.send_index(id)
            .map(|index| std::mem::take(&mut self.sends[index].attachments))
            .unwrap_or_default()
    }

    /// True when any accepted or in-flight send still has local staging files
    /// waiting to be seeded into Core's attachment cache.
    pub(crate) fn has_pending_sent_uploads(&self) -> bool {
        !self.pending_sent_uploads.is_empty()
            || self
                .sends
                .iter()
                .any(|send| !send.attachments.local_uploads.is_empty())
    }

    /// Restore a failed submission's attachments back into an empty composer
    /// tray, optionally marking local uploads as failed or staged.
    pub(crate) fn restore_draft_attachments(
        &mut self,
        attachments: &SendAttachments,
        error_code: Option<&str>,
    ) {
        self.restore_draft_attachments_with_state(
            attachments,
            AppDraftUploadState::Failed,
            error_code,
        );
    }

    fn restore_draft_attachments_with_state(
        &mut self,
        attachments: &SendAttachments,
        upload_state: AppDraftUploadState,
        error_code: Option<&str>,
    ) {
        if attachments.is_empty()
            || !self.draft_local_uploads.is_empty()
            || !self.draft_remote_refs.is_empty()
        {
            return;
        }
        self.draft_local_uploads = attachments
            .local_uploads
            .iter()
            .cloned()
            .map(|mut upload| {
                upload.upload_state = upload_state;
                upload.error = error_code.map(str::to_owned);
                upload
            })
            .collect();
        self.draft_remote_refs = attachments.remote_refs.clone();
        self.bump();
    }

    /// Refresh sealed attachment handles on existing timeline items after a
    /// history re-read yields freshly sealed handles for expired ones.
    pub(crate) fn update_attachment_refs(
        &mut self,
        fresh: &std::collections::HashMap<String, String>,
    ) -> bool {
        if fresh.is_empty() {
            return false;
        }
        let mut changed = false;
        for item in &mut self.timeline {
            for block in &mut item.blocks {
                match &mut block.payload {
                    crate::app_state::snapshot::BlockPayload::Attachment {
                        cache_key,
                        reference,
                        ..
                    } => {
                        let key = super::attachments::stable_attachment_key(cache_key, reference);
                        if let Some(updated) = fresh.get(&key) {
                            if !updated.is_empty() && reference != updated {
                                *reference = updated.clone();
                                changed = true;
                            }
                        }
                    }
                    crate::app_state::snapshot::BlockPayload::Tool { attachments, .. } => {
                        for attachment in attachments.iter_mut() {
                            let key = super::attachments::stable_attachment_key(
                                &attachment.cache_key,
                                &attachment.reference,
                            );
                            if let Some(updated) = fresh.get(&key) {
                                if !updated.is_empty() && &attachment.reference != updated {
                                    attachment.reference = updated.clone();
                                    changed = true;
                                }
                            }
                        }
                    }
                    _ => {}
                }
            }
        }
        if changed {
            self.bump();
        }
        changed
    }

    /// Validate the current draft payload before a submission starts.
    pub(crate) fn validate_draft_attachments(&self) -> Result<(), AppError> {
        validate_send_attachments(&self.draft_local_uploads, &self.draft_remote_refs)
    }

    /// Keep accepted local uploads until their committed user message arrives
    /// with Host `cache_key`s so Core can seed its local attachment cache.
    /// Returns any overflow entries evicted by the bound so the controller can
    /// delete their staging files outside the pure store.
    pub(crate) fn remember_sent_uploads(
        &mut self,
        uploads: Vec<AppDraftLocalUpload>,
    ) -> Vec<AppDraftLocalUpload> {
        const MAX_PENDING_SENT_UPLOADS: usize = 32;
        self.pending_sent_uploads.extend(uploads);
        if self.pending_sent_uploads.len() > MAX_PENDING_SENT_UPLOADS {
            let overflow = self.pending_sent_uploads.len() - MAX_PENDING_SENT_UPLOADS;
            self.pending_sent_uploads.drain(..overflow).collect()
        } else {
            Vec::new()
        }
    }

    /// Drain pending sent uploads before resetting or closing a conversation
    /// so the controller can delete their temporary staging files.
    pub(crate) fn drain_pending_sent_uploads(&mut self) -> Vec<AppDraftLocalUpload> {
        std::mem::take(&mut self.pending_sent_uploads)
    }

    /// Match and take one recently-sent local upload for a committed user
    /// attachment block, checking both `pending_sent_uploads` and in-flight
    /// sends (in case the live commit arrived before the send receipt).
    pub(crate) fn take_matching_sent_upload(
        &mut self,
        name: &str,
        media_type: &str,
    ) -> Option<AppDraftLocalUpload> {
        let is_image = crate::api::is_image_media_type(media_type);
        let find_match = |list: &[AppDraftLocalUpload]| -> Option<usize> {
            list.iter()
                .position(|u| u.name == name && u.media_type == media_type)
                .or_else(|| list.iter().position(|u| u.name == name))
                .or_else(|| {
                    is_image.then(|| {
                        list.iter()
                            .position(|u| crate::api::is_image_media_type(&u.media_type))
                    })?
                })
        };
        if let Some(index) = find_match(&self.pending_sent_uploads) {
            return Some(self.pending_sent_uploads.remove(index));
        }
        for send in self.sends.iter_mut().rev() {
            if let Some(index) = find_match(&send.attachments.local_uploads) {
                return Some(send.attachments.local_uploads.remove(index));
            }
        }
        None
    }

    /// Remove one pending/sent upload by its staging path, so a later seed
    /// cannot pick the same bytes twice.
    pub(crate) fn take_upload_by_staging_path(
        &mut self,
        staging_path: &str,
    ) -> Option<AppDraftLocalUpload> {
        if let Some(index) = self
            .pending_sent_uploads
            .iter()
            .position(|upload| upload.staging_path == staging_path)
        {
            return Some(self.pending_sent_uploads.remove(index));
        }
        for send in self.sends.iter_mut().rev() {
            if let Some(index) = send
                .attachments
                .local_uploads
                .iter()
                .position(|upload| upload.staging_path == staging_path)
            {
                return Some(send.attachments.local_uploads.remove(index));
            }
        }
        None
    }

    /// Build cache seeds only for the committed messages that actually proved
    /// retired outbox entries. A history baseline can contain older attachment
    /// messages; they must never consume a newer submission's staged upload
    /// (and thereby seed the wrong cache key or delete its only local bytes).
    pub(crate) fn take_sent_upload_seeds_for_retired(
        &mut self,
        retired: &[crate::app_state::stores::outbox::RetiredOutboxEntry],
        committed_messages: &[ConversationMessage],
    ) -> Vec<(AppDraftLocalUpload, String, String, String)> {
        let mut seeds = Vec::new();
        for retired in retired {
            let Some(message) = committed_messages
                .iter()
                .find(|message| message.message_id == retired.committed_message_id)
            else {
                continue;
            };
            let mut uploads = retired.entry.attachments.local_uploads.clone();
            for block in &message.blocks {
                let Some(crate::conversation::content_block::Content::Attachment(attachment)) =
                    block.content.as_ref()
                else {
                    continue;
                };
                let is_image = crate::api::is_image_media_type(&attachment.media_type);
                let position = uploads
                    .iter()
                    .position(|upload| {
                        upload.name == attachment.name && upload.media_type == attachment.media_type
                    })
                    .or_else(|| {
                        uploads
                            .iter()
                            .position(|upload| upload.name == attachment.name)
                    })
                    .or_else(|| {
                        is_image.then(|| {
                            uploads.iter().position(|upload| {
                                crate::api::is_image_media_type(&upload.media_type)
                            })
                        })?
                    });
                let Some(position) = position else {
                    continue;
                };
                let picked = uploads.remove(position);
                let upload = self
                    .take_upload_by_staging_path(&picked.staging_path)
                    .unwrap_or(picked);
                seeds.push((
                    upload,
                    attachment.cache_key.clone(),
                    attachment.attachment_ref.clone(),
                    attachment.media_type.clone(),
                ));
            }
        }
        seeds
    }

    /// Clear the composer after the Host accepted a submission.
    ///
    /// Returns the staged uploads whose temporary files the controller must
    /// delete.
    #[cfg(test)]
    pub(crate) fn clear_composer_after_accepted_send(&mut self) -> Vec<AppDraftLocalUpload> {
        let cleared = std::mem::take(&mut self.draft_local_uploads);
        let had_refs = !self.draft_remote_refs.is_empty();
        let had_draft = self.draft.take().is_some();
        self.draft_remote_refs.clear();
        self.completion = None;
        if !cleared.is_empty() || had_refs || had_draft {
            self.bump();
        }
        cleared
    }

    /// Persisted draft document: text plus attachment metadata.
    pub(crate) fn draft_document(&self) -> DraftDocument {
        DraftDocument {
            text: self.draft.clone().unwrap_or_default(),
            remote_refs: self.draft_remote_refs.clone(),
            local_uploads: self.draft_local_uploads.clone(),
        }
    }

    /// Project one persisted draft document into the open conversation.
    pub(crate) fn apply_draft_document(&mut self, document: DraftDocument) {
        let text = (!document.text.is_empty()).then_some(document.text);
        let mut uploads = document.local_uploads;
        uploads.truncate(crate::app_state::stores::draft_attachments::MAX_FILES + 1);
        let mut refs = document.remote_refs;
        refs.truncate(crate::app_state::stores::draft_attachments::MAX_REMOTE_REFS);
        let changed = self.draft != text
            || self.draft_local_uploads != uploads
            || self.draft_remote_refs != refs;
        self.draft = text;
        self.draft_local_uploads = uploads;
        self.draft_remote_refs = refs;
        self.completion = None;
        if changed {
            self.bump();
        }
    }

    /// Drop every draft attachment without touching the draft text.
    pub(crate) fn clear_draft_attachments(&mut self) {
        let changed = !self.draft_local_uploads.is_empty() || !self.draft_remote_refs.is_empty();
        self.draft_local_uploads.clear();
        self.draft_cursor_utf16 = None;
        self.draft_remote_refs.clear();
        if changed {
            self.bump();
        }
    }

    /// Retained attachment payload of one submission for a retry.
    pub(crate) fn resend_attachments(&self, item_id: Option<&str>) -> SendAttachments {
        item_id
            .and_then(|item_id| self.send_attachments(item_id))
            .unwrap_or_else(|| self.draft_attachments())
    }

    /// Pause live observation (e.g. app backgrounded) without clearing the
    /// visible timeline, draft, or session identity.
    pub(crate) fn pause(&mut self) {
        if self.session.is_none() {
            return;
        }
        self.open_generation = self.open_generation.wrapping_add(1);
        // Known approvals survive backgrounding/reconnect; the next paged
        // observation attaches with an unloaded baseline that is not
        // authoritative, so keeping the loaded marker avoids clearing them.
        self.history_aligned = false;
        self.reconnecting_with_live_transport = false;
        self.availability = ConversationAvailability::Reconnecting;
        self.watch = WatchView {
            live: false,
            ended: false,
            reconnecting: true,
        };
        self.end_turn();
        self.interrupting = false;
        self.preview = LivePreview::default();
        self.paused = true;
        self.bump();
    }

    /// Begin reconnecting the currently open session without clearing timeline or draft.
    pub(crate) fn begin_reconnect(&mut self) -> Option<(SessionRef, u64)> {
        self.begin_reconnect_with_transport(false)
    }

    /// Begin reconnecting the currently open session, optionally skipping the
    /// transport `Reconnecting` badge when the Host link is already connected.
    pub(crate) fn begin_reconnect_with_transport(
        &mut self,
        transport_connected: bool,
    ) -> Option<(SessionRef, u64)> {
        let session = self.session.clone()?;
        self.open_generation = self.open_generation.wrapping_add(1);
        // Keep the last authoritative approvals-known marker across reconnect;
        // an unloaded baseline State must not erase the retained prompt.
        self.history_aligned = false;
        // A pending older-page read belongs to the previous generation; the
        // controller fences its late response by generation, so release the
        // slot/loading now instead of latching single-flight forever.
        self.invalidate_older_history();
        self.reconnecting_with_live_transport = transport_connected;
        self.paused = false;
        self.availability = ConversationAvailability::Reconnecting;
        self.error = None;
        self.history.error = None;
        if self.timeline.is_empty() {
            self.status = LoadStatus::Loading;
        }
        self.watch = WatchView {
            live: false,
            ended: false,
            reconnecting: true,
        };
        self.end_turn();
        self.interrupting = false;
        self.preview = LivePreview::default();
        self.bump();
        Some((session, self.open_generation))
    }

    /// Whether the open conversation for `host_id` is stuck in a recoverable
    /// offline/transient-failure state with no active watch. Terminal states
    /// never auto-reconnect.
    pub(crate) fn needs_auto_reconnect(&self, host_id: &str) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        if session.host_id != host_id {
            return false;
        }
        if matches!(
            self.availability,
            ConversationAvailability::Live
                | ConversationAvailability::Reconnecting
                | ConversationAvailability::SessionDeleted
        ) {
            return false;
        }
        if let Some(error) = self.error.as_ref() {
            if matches!(
                error.code,
                ErrorCode::Revoked
                    | ErrorCode::Unauthorized
                    | ErrorCode::AuthenticationRequired
                    | ErrorCode::AuthorizationExpired
                    | ErrorCode::NotFound
                    | ErrorCode::ProtocolIncompatible
                    | ErrorCode::Unsupported
            ) {
                return false;
            }
        }
        matches!(
            self.availability,
            ConversationAvailability::HostOffline | ConversationAvailability::AgentOffline
        ) || self.status == LoadStatus::Failed
    }

    /// Whether a foreground resume or a network recovery must reattach the open
    /// conversation for `host_id`.
    ///
    /// Covers the shell-paused observation (the app was backgrounded) as well as
    /// the recoverable offline states `needs_auto_reconnect` already retries. The
    /// controller only calls this after confirming no live observation is
    /// running, so `Reconnecting` here means "paused, waiting for a foreground
    /// wake" rather than "reattach already in flight".
    pub(crate) fn needs_resume_reconnect(&self, host_id: &str) -> bool {
        let Some(session) = self.session.as_ref() else {
            return false;
        };
        if session.host_id != host_id {
            return false;
        }
        self.paused || self.needs_auto_reconnect(host_id)
    }

    pub(crate) fn watch_ended(&mut self) {
        self.paused = false;
        self.watch.ended = true;
        if matches!(
            self.availability,
            ConversationAvailability::Live | ConversationAvailability::Reconnecting
        ) {
            // A bare observation-stream end carries no error: the Host dropped
            // or restarted the watch, so the loss is transient and the Host may
            // already be back. Classify it recoverable so the monitor's next
            // `Connected` transition, a foreground resume, or a network restore
            // reattaches it. Only an explicit terminal error keeps the terminal
            // `Unavailable` projection.
            self.availability = if self.error.is_some() {
                ConversationAvailability::Unavailable
            } else {
                ConversationAvailability::HostOffline
            };
            if !self.timeline.is_empty() {
                self.history.cached = true;
            }
        }
        self.stop_live_execution();
        self.preview = LivePreview::default();
        self.bump();
    }

    pub(crate) fn set_delivery(&mut self, choice: AppDeliveryChoice) -> bool {
        let projection = CapabilityProjection::from_session(self.capabilities.as_ref());
        if !projection
            .delivery_choices(self.running())
            .contains(&choice)
        {
            return false;
        }
        if self.selected_delivery != Some(choice) {
            self.selected_delivery = Some(choice);
            self.bump();
        }
        true
    }

    /// Record the instance's configured running-delivery preference.
    ///
    /// Any advertised choice is accepted: a preference the current source does
    /// not offer is not an error, it just falls back through the delivery
    /// policy. The revision changes only when the effective preference changes.
    pub(crate) fn set_default_running_delivery(&mut self, delivery: AppDeliveryChoice) -> bool {
        if self.default_running_delivery == delivery {
            return false;
        }
        self.default_running_delivery = delivery;
        self.bump();
        true
    }

    pub(crate) fn default_running_delivery(&self) -> AppDeliveryChoice {
        self.default_running_delivery
    }

    /// The persisted composer draft currently projected for the open session.
    pub(crate) fn draft(&self) -> Option<&str> {
        self.draft.as_deref()
    }

    pub(crate) fn draft_is_empty(&self) -> bool {
        self.draft.as_deref().is_none_or(str::is_empty)
    }

    /// Whether `item_id` still names a locally failed optimistic row. Only such
    /// a row may stand in for a resend's text; a committed row or another state
    /// belongs to a different attempt.
    pub(crate) fn is_local_failed_item(&self, item_id: &str) -> bool {
        self.timeline
            .iter()
            .any(|item| item.item_id == item_id && item.state == ItemState::Failed)
    }

    /// Whether the timeline already owns an uncommitted bubble for `text`.
    ///
    /// A pending, failed or uncertain row still renders the text, so a failed
    /// resend must not also copy it into the composer draft.
    /// True when the open timeline currently holds an optimistic bubble for
    /// this submission (either by client id or by matching non-empty text).
    pub(crate) fn has_local_bubble_owning_send(&self, client_id: &str, text: &str) -> bool {
        self.timeline.iter().any(|item| {
            matches!(
                item.state,
                ItemState::Pending | ItemState::Failed | ItemState::Uncertain
            ) && (item.client_id.as_deref() == Some(client_id)
                || (!text.is_empty() && text_of(item) == Some(text)))
        })
    }

    // -- live events --------------------------------------------------------

    /// Apply one observation event and describe the deltas a shell must render.
    pub(crate) fn apply_event(&mut self, event: &SessionEvent) -> Vec<LiveDelta> {
        let Some(session) = self.session.clone() else {
            return Vec::new();
        };
        if event.session != session.key() {
            return Vec::new();
        }
        match &event.payload {
            SessionEventPayload::Conversation(update) => self.apply_view_update(&session, update),
            SessionEventPayload::Questions(view) => {
                self.apply_questions(view.clone());
                if view.freshness == CoreFreshness::Current {
                    self.restore_live_on_event();
                }
                self.bump();
                vec![LiveDelta::QuestionsChanged {
                    session,
                    freshness: questions_view(&self.questions).freshness,
                    batches: self.questions.batches.len().try_into().unwrap_or(u32::MAX),
                    questions: questions_view(&self.questions),
                }]
            }
            SessionEventPayload::HistorySnapshot(snapshot) => {
                self.apply_history_snapshot(snapshot);
                self.bump();
                Vec::new()
            }
            SessionEventPayload::HistoryUnavailable { code } => {
                let error = AppError::from_code(code);
                let availability = availability_for_history_code(code);
                let has_cached = self.timeline.iter().any(|item| !is_optimistic(item));
                let unavailability = HistoryUnavailability::from_code(code);
                let initial_history_failure = !has_cached && self.status == LoadStatus::Loading;
                let retained_history_failure =
                    initial_history_failure && unavailability == HistoryUnavailability::Retained;
                if has_cached {
                    self.status = LoadStatus::Ready;
                    self.history.cached = true;
                    self.history.loading = false;
                } else {
                    if self.status == LoadStatus::Loading {
                        self.status = LoadStatus::Failed;
                    }
                    self.history.loading = false;
                    self.history.error = Some(error.clone());
                }
                self.availability = availability;
                self.history_aligned = true;
                self.error = Some(error);
                if retained_history_failure {
                    self.history_availability = HistoryAvailability::Unavailable;
                }
                self.stop_live_execution();
                let had_preview = !self.preview.is_empty();
                self.preview = LivePreview::default();
                self.bump();
                let mut deltas = Vec::new();
                if had_preview {
                    deltas.push(LiveDelta::PreviewCleared {
                        session: session.clone(),
                    });
                }
                deltas.push(LiveDelta::Notice {
                    session: Some(session),
                    code: code.clone(),
                });
                deltas
            }
        }
    }

    fn apply_view_update(&mut self, session: &SessionRef, update: &ViewUpdate) -> Vec<LiveDelta> {
        match update {
            ViewUpdate::State(state) => {
                let host_running = !matches!(
                    state.run_phase,
                    RunPhase::Idle | RunPhase::SourceUnavailable | RunPhase::Unspecified
                );
                let approvals_loaded = self.approvals_loaded || state.approvals_loaded;
                let approvals: Vec<ApprovalInfo> = if state.approvals_loaded {
                    state
                        .approvals
                        .iter()
                        .filter(|approval| {
                            !self.approval_resolved(&approval.approval_id, approval.version)
                        })
                        .map(approval_info)
                        .collect()
                } else {
                    // Only an authoritative ApprovalList-bearing State may
                    // replace the pending set. A fresh or resumed observation
                    // (including after pause/reconnect, where the loaded marker
                    // is kept) attaches with an empty approval cache while its
                    // bounded read is in flight or retrying; that baseline must
                    // not silently clear a known approval prompt. A real
                    // authoritative empty State still clears a resolved prompt.
                    self.approvals.clone()
                };
                let recovered_live = self.restore_live_on_event();
                let before_running = self.running();
                let before_working = self.working();
                let was_authoritative_running = self.turn.authoritative_running;
                if host_running {
                    self.turn.host_running = true;
                    self.turn.authoritative_running = true;
                } else {
                    // An idle Host ends the attributed turn, but a pending
                    // optimistic submission may still start the next one.
                    self.clear_turn();
                    // An authoritative turn boundary is a completed turn when
                    // no per-attempt outcome already classified it as failed.
                    if was_authoritative_running && self.last_turn_phase.is_none() {
                        self.last_turn_phase = Some(SessionActivityPhase::Completed);
                    }
                }
                let effective_running = self.running();
                let effective_working = self.working();
                let cleared_preview = !effective_running && self.preview != LivePreview::default();
                if cleared_preview {
                    self.preview = LivePreview::default();
                }
                let changed = before_running != effective_running
                    || before_working != effective_working
                    || self.approvals != approvals
                    || self.approvals_loaded != approvals_loaded
                    || recovered_live
                    || cleared_preview;
                if let Some(queue) = self.queue.as_mut() {
                    queue.running = effective_running;
                }
                self.approvals = approvals;
                self.approvals_loaded = approvals_loaded;
                if changed {
                    self.bump();
                }
                let mut deltas = vec![LiveDelta::ApprovalsChanged {
                    session: session.clone(),
                    approvals: self.approvals.iter().map(approval_item).collect(),
                }];
                if cleared_preview {
                    deltas.push(LiveDelta::PreviewCleared {
                        session: session.clone(),
                    });
                }
                deltas
            }
            ViewUpdate::Preview {
                attempt,
                block_id,
                kind,
                text,
                replace,
                incomplete,
            } => {
                let first = self.preview.attempt_id.as_deref() != Some(attempt.attempt_id.as_str());
                let recovered_live = self.restore_live_on_event();
                let before_running = self.running();
                if !*incomplete {
                    // Live output is an observed turn start even when an
                    // accepted submission already claims the turn.
                    self.turn.host_running = true;
                }
                let changed = apply_preview(&mut self.preview, update);
                let started_running = !before_running && self.running();
                if first || started_running || recovered_live {
                    self.bump();
                }
                if !changed {
                    return Vec::new();
                }
                let kind = crate::app_state::timeline::preview_kind(*kind);
                let delta = match kind {
                    PreviewKind::Text => LiveDelta::TextDelta {
                        session: session.clone(),
                        attempt_id: attempt.attempt_id.clone(),
                        block_id: block_id.clone(),
                        chunk: text.clone(),
                        replace: *replace,
                        incomplete: *incomplete,
                    },
                    PreviewKind::Reasoning => LiveDelta::ReasoningDelta {
                        session: session.clone(),
                        attempt_id: attempt.attempt_id.clone(),
                        block_id: block_id.clone(),
                        chunk: text.clone(),
                        replace: *replace,
                        incomplete: *incomplete,
                    },
                };
                vec![delta]
            }
            ViewUpdate::ToolActivity(activity) => {
                // Single ownership: once a call_id is committed in the timeline,
                // never re-insert it into preview.tools or emit ToolDelta.
                if has_committed_tool(&self.timeline, &activity.id.call_id) {
                    return Vec::new();
                }
                let first = !self
                    .preview
                    .tools
                    .iter()
                    .any(|tool| tool.call_id == activity.id.call_id);
                let recovered_live = self.restore_live_on_event();
                let before_running = self.running();
                if activity.state == crate::conversation::ToolState::Running {
                    self.turn.host_running = true;
                }
                apply_preview(&mut self.preview, update);
                let started_running = !before_running && self.running();
                if first || started_running || recovered_live {
                    self.bump();
                }
                vec![LiveDelta::ToolDelta {
                    session: session.clone(),
                    attempt_id: activity
                        .attempt
                        .as_ref()
                        .map(|attempt| attempt.attempt_id.clone()),
                    call_id: activity.id.call_id.clone(),
                    name: activity.name.clone(),
                    summary: crate::app_state::policy::normalize_tool_summary(
                        activity.summary.as_deref(),
                        &activity.name,
                    ),
                    state: crate::app_state::policy::tool_state(activity),
                    progress: activity.progress.clone(),
                    failure_code: activity.failure_code.clone(),
                }]
            }
            ViewUpdate::Message {
                message,
                origin,
                preview_prefix: _,
            } => {
                let item = item_from_message(message, origin.as_ref());
                let mut deltas = Vec::new();
                let is_assistant = message.role == crate::conversation::MessageRole::Assistant;
                let prev_blocks = if is_assistant {
                    self.preview
                        .attempt_id
                        .clone()
                        .map(|attempt_id| (attempt_id, self.preview.blocks.clone()))
                } else {
                    None
                };
                let preview_changed = apply_preview(&mut self.preview, update);
                if preview_changed && is_assistant {
                    if let Some((attempt_id, blocks)) = prev_blocks {
                        for block in blocks {
                            deltas.push(LiveDelta::BlockFinished {
                                session: session.clone(),
                                attempt_id: attempt_id.clone(),
                                block_id: block.block_id,
                            });
                        }
                    }
                    deltas.push(LiveDelta::PreviewCleared {
                        session: session.clone(),
                    });
                }
                let delivery_id = message.delivery_id.as_deref();
                if let Some(client_id) =
                    reconcile_optimistic(&mut self.timeline, item.clone(), delivery_id)
                {
                    self.settle_send(&client_id);
                    // A hydrated carried send can reconcile its optimistic
                    // bubble here while its carried stop is still armed; the
                    // live commit is proof for that stop too.
                    self.mark_carried_live_commit(Some(&client_id), text_of(&item));
                } else {
                    if item.role == crate::app_state::snapshot::ItemRole::User {
                        self.mark_carried_live_commit(delivery_id, text_of(&item));
                    }
                    insert_committed(&mut self.timeline, item.clone());
                }
                self.timeline_revision = self.timeline_revision.wrapping_add(1);
                deltas.push(LiveDelta::MessageCommitted {
                    session: session.clone(),
                    item,
                });
                self.restore_live_on_event();
                self.mark_ready();
                self.bump();
                deltas
            }
            ViewUpdate::AttemptEnded { attempt, outcome } => {
                // Previews travel on the best-effort lane while end events use
                // the reliable lane. A delayed end for an older attempt must
                // not clear the preview or running state of a newer one.
                if self
                    .preview
                    .attempt_id
                    .as_deref()
                    .is_some_and(|current| current != attempt.attempt_id)
                {
                    return Vec::new();
                }
                let was_running = self.running();
                // DSH emits AttemptEnded per LLM step inside a multi-step turn,
                // while authoritative turn boundaries arrive as ViewUpdate::State
                // (Running on turn/start, Idle on turn/end). While the Host has
                // reported an active turn, a committed step clears only its
                // preview and waits for State(Idle) to end the turn cleanly.
                let keep_for_host_turn =
                    self.turn.authoritative_running && *outcome == AttemptOutcome::Committed;
                if !keep_for_host_turn {
                    self.end_turn();
                    // Record the terminal phase of the turn this attempt owned.
                    // A step that stays inside an authoritative Host turn never
                    // reaches here, so a multi-step turn ends only once.
                    match outcome {
                        AttemptOutcome::Committed => {
                            self.last_turn_phase = Some(SessionActivityPhase::Completed);
                        }
                        AttemptOutcome::Interrupted
                        | AttemptOutcome::Abandoned
                        | AttemptOutcome::AttemptFailed => {
                            self.last_turn_phase = Some(SessionActivityPhase::Failed);
                        }
                        AttemptOutcome::Unspecified => {}
                    }
                }
                let preview_changed = apply_preview(&mut self.preview, update);
                let had_preview = !self.preview.is_empty();
                self.preview = LivePreview::default();
                let running_changed = was_running != self.running();
                if !preview_changed && !had_preview && !running_changed {
                    return Vec::new();
                }
                self.bump();
                let mut deltas = vec![LiveDelta::AttemptEnded {
                    session: session.clone(),
                    attempt_id: attempt.attempt_id.clone(),
                    outcome: outcome.as_str_name().to_owned(),
                    committed: *outcome == AttemptOutcome::Committed,
                }];
                if preview_changed || had_preview {
                    deltas.push(LiveDelta::PreviewCleared {
                        session: session.clone(),
                    });
                }
                deltas
            }
            ViewUpdate::Reset => {
                let changed = apply_preview(&mut self.preview, update);
                if changed {
                    self.bump();
                }
                let mut deltas = Vec::new();
                if changed {
                    deltas.push(LiveDelta::PreviewCleared {
                        session: session.clone(),
                    });
                }
                deltas.push(LiveDelta::Notice {
                    session: Some(session.clone()),
                    code: "live_reset".to_owned(),
                });
                deltas
            }
        }
    }

    fn restore_live_on_event(&mut self) -> bool {
        if self.history_availability == HistoryAvailability::Unavailable {
            // The live lane is attached (an event arrived), but the initial
            // history failure remains observable until a history baseline
            // arrives. Keep availability and errors untouched and only report
            // the watch transition to the caller.
            let changed = !self.watch.live || self.watch.ended || self.watch.reconnecting;
            self.watch.live = true;
            self.watch.ended = false;
            self.watch.reconnecting = false;
            self.paused = false;
            return changed;
        }
        if self.availability != ConversationAvailability::Live
            || !self.watch.live
            || self.watch.ended
            || self.watch.reconnecting
            || self.error.is_some()
            || self.history.error.is_some()
        {
            self.availability = ConversationAvailability::Live;
            self.error = None;
            self.watch.live = true;
            self.watch.ended = false;
            self.watch.reconnecting = false;
            self.paused = false;
            self.history.error = None;
            if self.status == LoadStatus::Failed {
                self.status = LoadStatus::Ready;
            }
            if self.older_history_request.is_some() {
                // An older-page read that began before the unavailable blip is
                // still pending; restore its loading projection so the spinner
                // and single-flight agree once the live lane is back.
                self.history.loading = true;
            }
            return true;
        }
        false
    }

    fn apply_questions(&mut self, mut view: QuestionView) {
        view.batches
            .retain(|batch| !self.question_resolved(&batch.batch_id, batch.version));
        // Only `Current` may establish an empty pending collection. A fresh or
        // resumed observation attaches with a non-authoritative `loading`
        // baseline (and an outage can deliver `unavailable` with no accepted
        // state) before the bounded question read returns; neither may erase a
        // batch the user still has to answer. `Unsupported` is authoritative
        // that the Agent cannot ask questions, so it does clear them.
        if !matches!(
            view.freshness,
            CoreFreshness::Current | CoreFreshness::Unsupported
        ) && view.batches.is_empty()
            && !self.questions.batches.is_empty()
        {
            view.batches = std::mem::take(&mut self.questions.batches);
            view.stamp = self.questions.stamp.clone();
        }
        self.questions = view;
    }

    pub(crate) fn apply_history_snapshot(&mut self, snapshot: &HistorySnapshot) {
        let incoming: Vec<TimelineItem> = snapshot
            .page
            .messages
            .iter()
            .map(|message| item_from_message(message, None))
            .collect();
        let mut preserved_prefix = false;
        let mut tail_merged = false;
        let previous_covers_history = self.baseline_covers_history;
        let accepted = match snapshot.continuity {
            HistoryContinuity::Replacement => {
                let empty = if matches!(snapshot.page.source, HistorySource::Online)
                    && snapshot.page.complete
                {
                    EmptyReplacement::Authoritative
                } else {
                    EmptyReplacement::PreserveCommitted
                };
                let same_projection =
                    self.history_projection.as_deref() == Some(snapshot.page.projection.as_str());
                if !self.history.cached
                    && same_projection
                    && has_committed_overlap(&self.timeline, &incoming)
                {
                    // Mid-session/mid-turn reconnects often deliver a fresh tail
                    // page that overlaps the already-loaded online window. Merge
                    // at the tail instead of evicting the loaded prefix and
                    // active turn behind "Load earlier".
                    let page_oldest = incoming.first().map(|item| item.item_id.clone());
                    merge_tail_history(&mut self.timeline, incoming);
                    let merged_oldest = self
                        .timeline
                        .iter()
                        .find(|item| !is_optimistic(item))
                        .map(|item| item.item_id.clone());
                    // Paging state describes the whole loaded window. Keep the
                    // previous continuation only when a genuinely older loaded
                    // prefix survived the merge; a complete page (no older
                    // history exists) or a page whose oldest row is now the
                    // window's oldest supersedes it. Keeping the old cursor in
                    // those cases leaves a continuation that points inside the
                    // merged window, which the Host read rejects as
                    // non-progressing instead of loading the next older page.
                    preserved_prefix = !snapshot.page.complete && merged_oldest != page_oldest;
                    tail_merged = true;
                    true
                } else {
                    replace_history(&mut self.timeline, incoming, empty);
                    // A replacement page is a fresh window; the budget check
                    // after this update recomputes whether it still fits.
                    self.history.window_capped = false;
                    true
                }
            }
            HistoryContinuity::Continuous => self.prepend_within_window(incoming),
        };
        if !accepted {
            if matches!(snapshot.page.source, HistorySource::Online) {
                self.restore_live_on_event();
            }
            self.cap_window();
            return;
        }
        self.baseline_established = true;
        // Track authoritative coverage of the whole history, not merely the
        // size of the visible user window. Only an online view that reaches the
        // oldest history row can prove no older look-alike exists outside the
        // window: a cached page is a device-local subset and a bounded page
        // leaves older history unloaded. A tail merge keeps whatever older
        // prefix was already loaded, so it covers complete history only when
        // the previous window did or the incoming page itself is complete.
        let online_complete =
            matches!(snapshot.page.source, HistorySource::Online) && snapshot.page.complete;
        self.baseline_covers_history = match snapshot.continuity {
            HistoryContinuity::Replacement if tail_merged => {
                previous_covers_history || online_complete
            }
            HistoryContinuity::Replacement => online_complete,
            HistoryContinuity::Continuous => previous_covers_history || online_complete,
        };
        // Any accepted history snapshot replaces/repairs the committed window;
        // an older-page response requested against the previous window is now
        // stale and must not be spliced onto this one.
        self.invalidate_older_history();
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.history_projection = Some(snapshot.page.projection.clone());
        if !preserved_prefix {
            self.history_continuation = snapshot
                .page
                .continuation
                .as_ref()
                .map(|continuation| continuation.to_string());
            self.history.has_more = self.history_continuation.is_some();
            self.history.complete = snapshot.page.complete;
        }
        self.history.loading = false;
        self.history.error = None;
        self.history_availability = HistoryAvailability::Available;
        if snapshot.page.source == HistorySource::Online {
            self.history_aligned = true;
        }
        match snapshot.page.source {
            HistorySource::Online => {
                self.restore_live_on_event();
                // Every online `HistorySnapshot` is a fresh baseline or repair
                // merge from the Host, including a `Continuous` baseline after
                // a cached window. Older-page pagination uses `apply_older_page`
                // and never comes through this path, so it cannot clear the
                // cached marker.
                self.history.cached = false;
            }
            HistorySource::Cache => {
                self.history.cached = true;
            }
        }
        if let Some(session) = self.session.clone() {
            // A live commit that arrived while another conversation was current
            // is dropped from the UI timeline. A reopened baseline containing
            // the committed user message is the remaining proof for a carried
            // deferred stop; reconcile it before the controller claims one.
            self.reconcile_carried_stops_with_messages(&session, &snapshot.page.messages);
        }
        self.mark_ready();
    }

    // -- queue --------------------------------------------------------------

    /// Apply one queue response only while its refresh token is still current.
    ///
    /// Two queue readers can overlap (an event-driven refresh and an explicit
    /// one, or two taps). An older response completing last must not roll the
    /// queue, its running state or its counts back over a newer response.
    pub(crate) fn apply_queue(&mut self, token: OpToken, queue: &PendingQueue) {
        if !self.queue_fence.accepts(token) {
            return;
        }
        self.queue_read_epoch = self.queue_read_epoch.wrapping_add(1);
        // An authoritative read supersedes every local mutation projection.
        self.queue_pending_mutations.clear();
        self.queue_mutation_base = None;
        if queue.available {
            if queue.running {
                self.turn.host_running = true;
            } else {
                // The queue snapshot reports no turn, so the attributed turn
                // is over; a pending optimistic submission still projects one.
                self.clear_turn();
            }
        } else if queue.running {
            self.turn.host_running = true;
        }
        self.queue = Some(queue_view(queue));
        self.queue_status = LoadStatus::Ready;
        self.queue_error = None;
        self.bump();
    }

    /// Start one queue refresh and return its fence token.
    pub(crate) fn begin_queue(&mut self) -> OpToken {
        let token = self.queue_fence.begin();
        self.queue_status = LoadStatus::Loading;
        self.queue_error = None;
        self.bump();
        token
    }

    /// Project one queue mutation locally and return the state needed to roll
    /// it back if the Host refuses it.
    ///
    /// A Host queue mutation costs a round trip per action, and this store is
    /// the only thing the shell renders. Waiting for the authoritative read
    /// before moving the row leaves a tapped row unchanged for the whole
    /// waterfall, which reads as a dropped tap. The projection is fenced like a
    /// refresh: a newer authoritative read supersedes it, and a refusal undoes
    /// the inverse delta without disturbing another in-flight projection.
    pub(crate) fn begin_queue_mutation(
        &mut self,
        item_id: &str,
        action: PendingQueueAction,
        text: &str,
    ) -> QueueMutationRollback {
        // A read started before this projection would carry pre-mutation state,
        // so it is superseded; a read that completes later is authoritative and
        // makes the rollback unnecessary.
        self.queue_fence.begin();
        let read_epoch = self.queue_read_epoch;
        // Record only operations that change the currently projected queue;
        // the pre-mutation base is captured before the first pending operation
        // so any later refusal can recompute from base + remaining pending.
        let visible_effect = self.queue.as_ref().is_some_and(|queue| match action {
            PendingQueueAction::Remove | PendingQueueAction::Edit => {
                queue.items.iter().any(|item| item.item_id == item_id)
            }
            PendingQueueAction::Promote => queue
                .items
                .iter()
                .position(|item| item.item_id == item_id)
                .is_some_and(|index| index > 0),
        });
        let mutation_id = if visible_effect {
            self.queue_mutation_seq = self.queue_mutation_seq.wrapping_add(1);
            let id = self.queue_mutation_seq;
            if self.queue_pending_mutations.is_empty() {
                self.queue_mutation_base = self.queue.as_ref().map(|queue| queue.items.clone());
            }
            self.queue_pending_mutations.push(QueuePendingMutation {
                id,
                item_id: item_id.to_owned(),
                action,
                text: text.to_owned(),
            });
            self.project_pending_queue_mutations();
            Some(id)
        } else {
            None
        };
        self.bump();
        QueueMutationRollback {
            read_epoch,
            mutation_id,
        }
    }

    /// Recompute the displayed queue items from the pre-mutation base plus the
    /// still-pending operations in dispatch order.
    fn project_pending_queue_mutations(&mut self) {
        let Some(base) = self.queue_mutation_base.clone() else {
            return;
        };
        let mut items = base;
        for mutation in &self.queue_pending_mutations {
            apply_queue_mutation(&mut items, mutation);
        }
        if let Some(queue) = self.queue.as_mut() {
            queue.items = items;
        }
    }

    /// Withdraw one refused local queue projection and recompute the remaining
    /// pending operations over the base snapshot.
    ///
    /// Folding pending operations from the base in dispatch order (rather than
    /// applying per-action inverse deltas) makes overlapping refusals commute
    /// for Promote and mixed Edit/Remove actions whichever response settles
    /// first. A newer authoritative read is newer truth and supersedes every
    /// rollback; another local projection does not.
    pub(crate) fn rollback_queue_mutation(&mut self, rollback: QueueMutationRollback) -> bool {
        if self.queue_read_epoch != rollback.read_epoch {
            return false;
        }
        let Some(mutation_id) = rollback.mutation_id else {
            return false;
        };
        let Some(index) = self
            .queue_pending_mutations
            .iter()
            .position(|mutation| mutation.id == mutation_id)
        else {
            return false;
        };
        self.queue_pending_mutations.remove(index);
        if self.queue_pending_mutations.is_empty() {
            // The last pending operation was refused: restore the exact
            // pre-mutation observation.
            if let (Some(base), Some(queue)) =
                (self.queue_mutation_base.take(), self.queue.as_mut())
            {
                queue.items = base;
            }
        } else {
            self.project_pending_queue_mutations();
        }
        self.bump();
        true
    }

    /// Record a refresh failure only while its token is still current.
    pub(crate) fn fail_queue(&mut self, token: OpToken, error: AppError) {
        if !self.queue_fence.accepts(token) {
            return;
        }
        self.queue_status = LoadStatus::Failed;
        self.queue_error = Some(error);
        self.bump();
    }

    pub(crate) fn queue_available(&self) -> bool {
        self.queue.as_ref().is_some_and(|queue| queue.available)
    }

    // -- history ------------------------------------------------------------

    /// Begin one older-page read and return its fence token.
    ///
    /// The token is bound to the current continuation/projection window; any
    /// authoritative replacement, cached reload, or reopen/close invalidates it
    /// so a late response is dropped instead of being spliced onto a different
    /// window.
    /// Whether an older-page read already owns the window. A second read would
    /// overwrite its request slot: the first reply would clear the spinner and
    /// the surviving page would be dropped without an error.
    ///
    /// The request slot is the single source of truth. `history.loading` is
    /// only a projection that availability/history-error transitions may clear
    /// while the read is still on the wire; the slot stays owned until the
    /// response resolves it or an authoritative window replacement invalidates
    /// it.
    pub(crate) fn older_history_in_flight(&self) -> bool {
        self.older_history_request.is_some()
    }

    pub(crate) fn begin_older_history(&mut self) -> u64 {
        self.history_epoch = self.history_epoch.wrapping_add(1);
        let token = self.history_epoch;
        self.older_history_request = Some((
            token,
            self.history_continuation.clone(),
            self.history_projection.clone(),
        ));
        self.history.loading = true;
        self.history.error = None;
        self.bump();
        token
    }

    /// Drop any in-flight older-page request whose window was replaced.
    fn invalidate_older_history(&mut self) {
        if self.older_history_request.take().is_some() {
            self.history.loading = false;
        }
    }

    /// Apply one older page only while `token` still owns the current window
    /// and the page matches its continuation/projection. Returns true when the
    /// page was accepted; a stale/foreign response is ignored without touching
    /// the window or its continuation.
    pub(crate) fn apply_older_page(&mut self, token: u64, page: &HistoryPage) -> bool {
        let Some((active_token, expected_continuation, expected_projection)) =
            self.older_history_request.as_ref().cloned()
        else {
            return false;
        };
        if active_token != token {
            // A stale response from an invalidated request must not touch the
            // slot, the loading state or the window of the newer request that
            // now owns single-flight.
            return false;
        }
        self.older_history_request = None;
        let projection_matches = self
            .history_projection
            .as_deref()
            .is_none_or(|projection| projection == page.projection);
        if self.history_continuation != expected_continuation
            || self.history_projection != expected_projection
            || !projection_matches
        {
            self.history.loading = false;
            return false;
        }
        let incoming: Vec<TimelineItem> = page
            .messages
            .iter()
            .map(|message| item_from_message(message, None))
            .collect();
        if !self.prepend_within_window(incoming) {
            self.cap_window();
            self.history.loading = false;
            return false;
        }
        self.history_continuation = page
            .continuation
            .as_ref()
            .map(|continuation| continuation.to_string());
        self.history.has_more = self.history_continuation.is_some();
        self.history.complete = page.complete;
        // An older page extends the loaded window toward the oldest history
        // row. Once a complete online older page lands on a window that is not
        // cached or budget-capped, the whole history is visible and the
        // baseline becomes authoritative again.
        self.baseline_covers_history = self.baseline_covers_history
            || (!self.history.cached
                && !self.history.window_capped
                && matches!(page.source, HistorySource::Online)
                && page.complete);
        self.history.loading = false;
        self.history.error = None;
        self.bump();
        true
    }

    pub(crate) fn fail_older_history(&mut self, token: u64, error: AppError) -> bool {
        let Some((active_token, _, _)) = self.older_history_request.as_ref() else {
            return false;
        };
        if *active_token != token {
            // A stale failure must not clear the newer request's slot/loading
            // or surface its error over the window that request owns.
            return false;
        }
        self.older_history_request = None;
        self.history.loading = false;
        self.history.error = Some(error);
        self.bump();
        true
    }

    /// Replace the visible window with the local transcript cache.
    ///
    /// A cached window is complete for what the device holds: there is no
    /// continuation to request, and newer live items are preserved by the same
    /// replacement rule as an online replacement page.
    pub(crate) fn apply_cached_history(&mut self, messages: &[ConversationMessage]) {
        let incoming: Vec<TimelineItem> = messages
            .iter()
            .map(|message| item_from_message(message, None))
            .collect();
        replace_history(
            &mut self.timeline,
            incoming,
            EmptyReplacement::PreserveCommitted,
        );
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.older_history_request = None;
        if let Some(session) = self.session.clone() {
            self.reconcile_carried_stops_with_messages(&session, messages);
        }
        self.history.window_capped = false;
        self.history.loading = false;
        self.history.cached = true;
        self.history.has_more = false;
        self.history.complete = true;
        self.history.error = None;
        self.history_continuation = None;
        self.history_projection = None;
        self.older_history_request = None;
        self.history_availability = HistoryAvailability::Available;
        self.baseline_established = true;
        // A cached transcript is only what this device holds. It carries no
        // proof that the Host has no older messages, so the baseline it
        // installs is never authoritative until a complete online view lands.
        self.baseline_covers_history = false;
        self.status = LoadStatus::Ready;
        self.error = None;
        // The window and the cache marker always change together, so publish
        // even when the store was already Ready.
        self.bump();
    }

    pub(crate) fn fail_cached_history(&mut self, error: AppError) {
        self.history.loading = false;
        self.history.error = Some(error);
        self.bump();
    }

    pub(crate) fn history_continuation(&self) -> Option<String> {
        self.history_continuation.clone()
    }

    /// Whether the transcript window stopped accepting older pages because it
    /// reached its memory budget.
    pub(crate) fn history_window_capped(&self) -> bool {
        self.history.window_capped
    }

    // -- commands -----------------------------------------------------------

    /// Insert the optimistic user bubble (for non-Queue deliveries) and return
    /// its stable client id.
    #[cfg(test)]
    pub(crate) fn begin_send(
        &mut self,
        text: &str,
        now_unix_ms: i64,
        delivery: AppDeliveryChoice,
    ) -> String {
        self.begin_send_with_attachments(
            text,
            &SendAttachments::default(),
            now_unix_ms,
            delivery,
            None,
        )
    }

    /// Insert the optimistic user bubble (including any pending attachments)
    /// and return its stable client id.
    ///
    /// When `reuse_client_id` is `Some`, only that exact failed bubble is
    /// reused in place (preventing image-only or whitespace-trimmed resends
    /// from overwriting an unrelated failed bubble). When `None`, only an
    /// exact non-empty failed text match is reused.
    pub(crate) fn begin_send_with_attachments(
        &mut self,
        text: &str,
        attachments: &SendAttachments,
        now_unix_ms: i64,
        delivery: AppDeliveryChoice,
        reuse_client_id: Option<&str>,
    ) -> String {
        self.client_counter += 1;
        let new_id = format!("local-{}", self.client_counter);
        // A turn-starting submission begins a new activation; a queued one
        // waits behind the current turn and does not.
        if delivery != AppDeliveryChoice::Queue {
            self.last_turn_phase = None;
        }
        let queues_behind_running_turn = delivery == AppDeliveryChoice::Queue && self.running();
        let reuse_index = if queues_behind_running_turn {
            None
        } else if let Some(target_id) = reuse_client_id {
            self.timeline.iter().rposition(|item| {
                item.state == ItemState::Failed
                    && (item.item_id == target_id || item.client_id.as_deref() == Some(target_id))
            })
        } else if !text.trim().is_empty() {
            self.timeline.iter().rposition(|item| {
                // Only a definitively failed bubble may be retried in place. A
                // pending or uncertain row still owns its own in-flight send, so
                // reusing it would alias two distinct submissions onto one bubble
                // and let the first receipt settle the second.
                item.state == ItemState::Failed && text_of(item) == Some(text)
            })
        } else {
            None
        };
        let client_id = if queues_behind_running_turn {
            // Messages queued behind an active turn live in PendingQueueStrip;
            // never insert a transient optimistic bubble into the transcript.
            new_id
        } else if let Some(index) = reuse_index {
            // Retrying a failed bubble reuses its optimistic row instead of
            // rendering a duplicate bubble. The row reflects the new attempt,
            // so a previously failed bubble becomes pending again.
            let reuse_id = self.timeline[index].client_id.clone().unwrap_or(new_id);
            self.timeline[index] =
                optimistic_user_item_with_attachments(&reuse_id, text, attachments, now_unix_ms);
            reuse_id
        } else {
            self.timeline.push(optimistic_user_item_with_attachments(
                &new_id,
                text,
                attachments,
                now_unix_ms,
            ));
            new_id
        };
        self.command = AppCommandView {
            status: AppCommandStatus::Submitted,
            command_id: None,
            request_id: None,
            message_id: None,
            delivery: Some(delivery),
            error: None,
            reply_error: None,
        };
        self.claim_command_owner(CommandOwnerKind::Send);
        // A new attempt supersedes the previous quota block; it is set again
        // only if Access refuses this submission as well.
        self.quota = None;
        let sequence = self.client_counter;
        let send = Send {
            id: client_id.clone(),
            sequence,
            operation_id: None,
            text: text.to_owned(),
            delivery,
            interrupt_after_send: false,
            receipt_pending: true,
            state: SendState::Queued,
            outcome_unknown: false,
            optimistic: delivery != AppDeliveryChoice::Queue,
            owns_turn: false,
            attachments: SendAttachments::default(),
        };
        match self.send_index(&client_id) {
            // Retrying a failed text reuses its bubble, so it also replaces the
            // old submission under the same identity with a newer sequence.
            Some(index) => self.sends[index] = send,
            None => self.sends.push(send),
        }
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.bump();
        client_id
    }

    /// Drop one local-only optimistic row. Committed source messages are not
    /// removable through this path.
    pub(crate) fn discard_local_item(&mut self, item_id: &str) {
        let _ = self.discard_local_item_with_restore(item_id, false);
    }

    /// Drop one local-only optimistic row, optionally restoring its attachments
    /// back into the composer tray (for "Edit"). Returns any orphaned staging
    /// uploads that the controller should delete when not restored.
    pub(crate) fn discard_local_item_with_restore(
        &mut self,
        item_id: &str,
        restore_to_draft: bool,
    ) -> Vec<AppDraftLocalUpload> {
        let before = self.timeline.len();
        self.timeline
            .retain(|item| item.item_id != item_id || item.state == ItemState::Committed);
        let removed = self.timeline.len() != before;
        let mut orphaned = Vec::new();
        if let Some(index) = self.send_index(item_id) {
            self.sends[index].state = SendState::Failed;
            self.sends[index].optimistic = false;
            self.sends[index].receipt_pending = false;
            self.sends[index].interrupt_after_send = false;
            self.sends[index].outcome_unknown = false;
            let attachments = std::mem::take(&mut self.sends[index].attachments);
            if restore_to_draft {
                self.restore_draft_attachments_with_state(
                    &attachments,
                    AppDraftUploadState::Staged,
                    None,
                );
            } else {
                orphaned = attachments.local_uploads;
            }
        }
        if removed {
            self.timeline_revision = self.timeline_revision.wrapping_add(1);
            self.bump();
        }
        orphaned
    }

    pub(crate) fn begin_interrupt(&mut self) {
        // A stop that is actually being dispatched consumes every deferred
        // request for this turn; none may remain armed for a later event. A
        // live-committed carried stop that already dispatched its interrupt
        // stays only as command-lane proof until the submitting send settles.
        for send in &mut self.sends {
            send.interrupt_after_send = false;
        }
        if let Some(session) = self.session.as_ref() {
            self.carried_deferred_stops
                .retain(|carried| &carried.session != session || carried.stop_dispatched);
        }
        self.command = AppCommandView {
            status: AppCommandStatus::Submitted,
            ..AppCommandView::default()
        };
        self.claim_command_owner(CommandOwnerKind::Interrupt);
        self.interrupting = true;
        self.bump();
    }

    /// Move stops armed on in-flight sends of the current conversation into
    /// the cross-switch set before `open` clears their send rows. `close`
    /// drops them with the conversation instead of carrying them.
    fn carry_deferred_stops(&mut self) {
        let Some(session) = self.session.clone() else {
            return;
        };
        let baseline_tail = self
            .timeline
            .iter()
            .rev()
            .find(|item| !is_optimistic(item))
            .map(|item| item.item_id.clone());
        for send in &self.sends {
            if !send.interrupt_after_send
                || matches!(send.state, SendState::Failed | SendState::Rejected)
            {
                continue;
            }
            if self
                .carried_deferred_stops
                .iter()
                .any(|carried| carried.session == session && carried.client_id == send.id)
            {
                continue;
            }
            let known_user_ids: Vec<String> = self
                .timeline
                .iter()
                .filter(|item| {
                    !is_optimistic(item)
                        && item.role == ItemRole::User
                        && text_of(item) == Some(send.text.as_str())
                })
                .rev()
                .take(CARRIED_BASELINE_MATCHES)
                .map(|item| item.item_id.clone())
                .collect();
            self.carried_deferred_stops.push(CarriedDeferredStop {
                session: session.clone(),
                client_id: send.id.clone(),
                operation_id: send.operation_id.clone(),
                text: send.text.clone(),
                baseline_tail: baseline_tail.clone(),
                known_user_ids,
                origin_generation: self.open_generation,
                live_committed: matches!(send.state, SendState::Settled | SendState::Accepted),
                stop_dispatched: false,
            });
        }
        while self.carried_deferred_stops.len() > CARRIED_DEFERRED_STOPS {
            let evict = self
                .carried_deferred_stops
                .iter()
                .position(|carried| carried.stop_dispatched)
                .unwrap_or(0);
            self.carried_deferred_stops.remove(evict);
        }
    }

    /// Record that a committed user message on the currently open session
    /// matches a carried deferred stop whose transient `Send` row was cleared
    /// across a switch-and-reopen.
    fn mark_carried_live_commit(&mut self, delivery_id: Option<&str>, text: Option<&str>) {
        let Some(session) = self.session.clone() else {
            return;
        };
        self.mark_carried_live_commit_for_session(&session, None, delivery_id, text);
    }

    /// Record a live-commit proof for a carried deferred stop on `session`
    /// even when another conversation is currently open. The controller drops
    /// non-current conversation events from the UI timeline, but the commit
    /// still proves the in-flight send and must survive until that session is
    /// reopened.
    pub(crate) fn mark_carried_live_commit_for_session(
        &mut self,
        session: &SessionRef,
        origin_generation: Option<u64>,
        delivery_id: Option<&str>,
        text: Option<&str>,
    ) -> bool {
        let by_id = delivery_id.filter(|id| !id.is_empty()).and_then(|id| {
            self.carried_deferred_stops.iter().position(|carried| {
                carried.session == *session
                    && !carried.live_committed
                    && origin_generation
                        .is_none_or(|generation| carried.origin_generation == generation)
                    && (carried.client_id == id || carried.operation_id.as_deref() == Some(id))
            })
        });
        let index = by_id.or_else(|| {
            text.filter(|text| !text.is_empty()).and_then(|text| {
                self.carried_deferred_stops.iter().position(|carried| {
                    carried.session == *session
                        && !carried.live_committed
                        && origin_generation
                            .is_none_or(|generation| carried.origin_generation == generation)
                        && carried.text == text
                })
            })
        });
        if let Some(index) = index {
            self.carried_deferred_stops[index].live_committed = true;
            true
        } else {
            false
        }
    }

    /// Reconcile carried stops for `session` with committed user messages from
    /// a reopened baseline (cached history or a history snapshot, in
    /// chronological source order).
    ///
    /// Matches the durable delivery/operation identity first, then the sent
    /// text only for messages after the stop's baseline and never for an older
    /// identical message that was already visible when the stop was carried.
    pub(crate) fn reconcile_carried_stops_with_messages(
        &mut self,
        session: &SessionRef,
        messages: &[ConversationMessage],
    ) -> bool {
        let mut used: Vec<&str> = Vec::new();
        let mut changed = false;
        for index in 0..self.carried_deferred_stops.len() {
            let (client_id, operation_id, text, baseline_tail, known_user_ids) = {
                let carried = &self.carried_deferred_stops[index];
                if carried.session != *session || carried.live_committed {
                    continue;
                }
                (
                    carried.client_id.clone(),
                    carried.operation_id.clone(),
                    carried.text.clone(),
                    carried.baseline_tail.clone(),
                    carried.known_user_ids.clone(),
                )
            };
            let by_id = messages.iter().rev().find(|message| {
                message.role == crate::conversation::MessageRole::User
                    && !used.contains(&message.message_id.as_str())
                    && message.delivery_id.as_deref().is_some_and(|id| {
                        id == client_id.as_str() || operation_id.as_deref() == Some(id)
                    })
            });
            let matched = by_id.or_else(|| {
                let start = baseline_tail
                    .as_deref()
                    .and_then(|tail| {
                        messages
                            .iter()
                            .position(|message| message.message_id == tail)
                    })
                    .map_or(0, |position| position + 1);
                messages[start..].iter().rev().find(|message| {
                    message.role == crate::conversation::MessageRole::User
                        && !used.contains(&message.message_id.as_str())
                        && !known_user_ids.iter().any(|id| id == &message.message_id)
                        && !text.is_empty()
                        && message_text_block(message) == Some(text.as_str())
                })
            });
            if let Some(message) = matched {
                used.push(message.message_id.as_str());
                self.carried_deferred_stops[index].live_committed = true;
                changed = true;
            }
        }
        changed
    }

    /// Claim the carried stop that belongs to one submitting send proof.
    ///
    /// Matches the send's client identity, or its durable operation identity
    /// for a recovery proof. The claimed stop is removed so no later proof can
    /// dispatch a duplicate interrupt. When the submitting session is currently
    /// open, this also checks `interrupting` and runs [`Self::begin_interrupt`]
    /// so the UI reflects `Submitted` and prevents duplicate interrupts.
    pub(crate) fn take_carried_deferred_stop(
        &mut self,
        session: &SessionRef,
        client_id: Option<&str>,
        operation_id: Option<&str>,
    ) -> bool {
        self.take_carried_deferred_stop_matching(session, client_id, operation_id)
    }

    fn take_carried_deferred_stop_matching(
        &mut self,
        session: &SessionRef,
        client_id: Option<&str>,
        operation_id: Option<&str>,
    ) -> bool {
        let Some(index) = self.carried_deferred_stops.iter().position(|carried| {
            carried.session == *session
                && match (client_id, operation_id) {
                    (Some(client), _) => carried.client_id == client,
                    (None, Some(operation)) => carried.operation_id.as_deref() == Some(operation),
                    (None, None) => false,
                }
        }) else {
            return false;
        };
        let stop_dispatched = self.carried_deferred_stops[index].stop_dispatched;
        if stop_dispatched {
            // Keep the live-commit proof until the command lane settles; this
            // entry is no longer an armed stop and is evicted before armed
            // entries if the buffer reaches capacity.
            return false;
        }
        self.carried_deferred_stops.remove(index);
        if self.session.as_ref() == Some(session) {
            if self.interrupting {
                return false;
            }
            self.begin_interrupt();
        }
        true
    }

    /// Claim a carried deferred stop proved by a live commit that arrived on
    /// the reopened conversation before its command lane settled.
    ///
    /// The live event lane already proved the submission, so the armed stop
    /// must not wait for a receipt that may be delayed or never arrive. The
    /// entry stays as proof (marked `stop_dispatched`) until a command-lane
    /// outcome consumes it, so that outcome converges instead of reporting a
    /// failed send and no second interrupt can be dispatched.
    pub(crate) fn claim_live_committed_carried_stop_for_current(&mut self) -> Option<String> {
        let session = self.session.clone()?;
        if self.interrupting {
            return None;
        }
        let index = self.carried_deferred_stops.iter().position(|carried| {
            carried.session == session && carried.live_committed && !carried.stop_dispatched
        })?;
        self.carried_deferred_stops[index].stop_dispatched = true;
        let client_id = self.carried_deferred_stops[index].client_id.clone();
        self.begin_interrupt();
        Some(client_id)
    }

    /// Consume a carried stop whose live commit already proved its submission,
    /// returning `Some(true)` when the stop still needs an interrupt RPC and
    /// `Some(false)` when a live commit on the reopened conversation already
    /// dispatched it. `None` means the proof does not belong to this send.
    pub(crate) fn converge_live_committed_carried_stop(
        &mut self,
        session: &SessionRef,
        client_id: Option<&str>,
        operation_id: Option<&str>,
        consume_dispatched: bool,
    ) -> Option<bool> {
        let index = self.carried_deferred_stops.iter().position(|carried| {
            carried.session == *session
                && carried.live_committed
                && match (client_id, operation_id) {
                    (Some(client), _) => carried.client_id == client,
                    (None, Some(operation)) => carried.operation_id.as_deref() == Some(operation),
                    (None, None) => false,
                }
        })?;
        let stop_dispatched = self.carried_deferred_stops[index].stop_dispatched;
        if stop_dispatched {
            // Remove the settled entry once the command lane itself has
            // converged; non-proving recovery calls pass `false` so a later
            // command-lane failure still converges.
            if consume_dispatched {
                self.carried_deferred_stops.remove(index);
            }
            return Some(false);
        }
        self.carried_deferred_stops.remove(index);
        if self.session.as_ref() == Some(session) {
            if self.interrupting {
                return Some(false);
            }
            self.begin_interrupt();
        }
        Some(true)
    }

    /// Drop a carried stop whose send proof failed before admission, so a late
    /// unrelated proof can never claim it.
    pub(crate) fn discard_carried_deferred_stop(
        &mut self,
        session: &SessionRef,
        client_id: Option<&str>,
        operation_id: Option<&str>,
    ) {
        self.carried_deferred_stops.retain(|carried| {
            carried.stop_dispatched
                || !(carried.session == *session
                    && match (client_id, operation_id) {
                        (Some(client), _) => carried.client_id == client,
                        (None, Some(operation)) => {
                            carried.operation_id.as_deref() == Some(operation)
                        }
                        (None, None) => false,
                    })
        });
    }

    /// Whether an accepted or settled turn-starting submission still owns a
    /// deferred stop that no interrupt RPC has consumed yet.
    ///
    /// A queued turn-starting send, or a submission whose command-lane outcome
    /// is still outstanding, keeps the stop with its own completion path so it
    /// is dispatched exactly once when the send is proven.
    pub(crate) fn deferred_interrupt_ready(&self) -> bool {
        if self.interrupting {
            return false;
        }
        let mut ready = false;
        for send in &self.sends {
            if send.delivery == AppDeliveryChoice::Queue {
                continue;
            }
            if send.receipt_pending || (send.state == SendState::Queued && !send.outcome_unknown) {
                return false;
            }
            if send.interrupt_after_send
                && matches!(send.state, SendState::Accepted | SendState::Settled)
            {
                ready = true;
            }
        }
        ready
    }

    /// Atomically claim a proof-driven deferred stop.
    ///
    /// Returns `true` only when an armed deferred stop exists and no
    /// turn-starting send is still in flight. The claim sets `interrupting` and
    /// clears every deferred flag in the same transition, so a second proof
    /// path (a live commit, receipt, convergence or recovery) can never
    /// dispatch a second stop for the same request.
    pub(crate) fn claim_deferred_interrupt(&mut self) -> bool {
        if !self.deferred_interrupt_ready() {
            return false;
        }
        self.begin_interrupt();
        true
    }

    /// Returns `true` when the caller should dispatch `backend.interrupt` now.
    /// Guards against double-taps while an interrupt is in flight, and defers
    /// the RPC when a turn-starting send is still in flight.
    pub(crate) fn request_interrupt(&mut self) -> bool {
        if self.interrupting {
            return false;
        }
        // An armed carried stop already owns a manual stop for this reopened
        // conversation's in-flight send. Hydrating that send without its own
        // stop flag must not turn the user's Stop tap into another deferred
        // arm: dispatch now and let `begin_interrupt` consume the carried stop.
        let carried_stop_armed = self.session.as_ref().is_some_and(|session| {
            self.carried_deferred_stops
                .iter()
                .any(|carried| &carried.session == session && !carried.stop_dispatched)
        });
        let mut deferred = false;
        if !carried_stop_armed {
            for send in &mut self.sends {
                if send.state == SendState::Queued
                    && !send.outcome_unknown
                    && send.delivery != AppDeliveryChoice::Queue
                {
                    send.interrupt_after_send = true;
                    deferred = true;
                }
            }
        }
        if deferred {
            self.end_turn();
            self.bump();
            return false;
        }
        self.begin_interrupt();
        true
    }

    /// Finish a stop RPC.
    ///
    /// The stop receipt becomes the most recent command and replaces the
    /// command banner, including a prior send's `reply_error`; the send's
    /// confirmation and read error stay on the retained-operation projection.
    pub(crate) fn finish_interrupt(&mut self, handle: &CommandHandle) {
        self.interrupting = false;
        if self.command_owner_kind == CommandOwnerKind::Interrupt {
            self.apply_command_receipt(handle);
        } else {
            // A newer send claimed the banner while the stop RPC was in flight;
            // its banner must not be replaced by the older interrupt receipt.
            self.bump();
        }
        if matches!(
            command_status(handle.status),
            AppCommandStatus::Accepted | AppCommandStatus::Settled
        ) && self.running()
        {
            self.end_turn();
            self.bump();
        }
    }

    pub(crate) fn apply_send_receipt(&mut self, client_id: &str, handle: &CommandHandle) {
        let status = command_status(handle.status);
        let Some(index) = self.send_index(client_id) else {
            // A submission this store no longer tracks owns no row and no turn.
            return;
        };
        // Receipts may rename, commit, fail or drop an optimistic row; bump
        // the transcript revision conservatively so attachment hydration can
        // never stay stale for a block promoted in place.
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.sends[index].receipt_pending = false;
        let delivery = Some(self.sends[index].delivery);
        let newest = self.is_newest_submission(client_id);
        let terminal = matches!(
            status,
            AppCommandStatus::Accepted | AppCommandStatus::Settled | AppCommandStatus::Rejected
        );
        // A terminal submission never becomes live again; a late receipt may
        // still reconcile its row, but it cannot revive the submission or its
        // claim on the turn.
        let failed = matches!(
            self.sends[index].state,
            SendState::Failed | SendState::Rejected
        );
        if status == AppCommandStatus::Uncertain {
            // The command lane could not say whether the Host applied this
            // send. No receipt is still pending, so the row must be marked
            // outcome-unknown like a hydrated `Uncertain` row; otherwise it
            // looks like an in-flight queued send and owns the deferred-stop
            // gate for the rest of the conversation.
            self.sends[index].outcome_unknown = true;
        }
        if terminal && !failed {
            self.sends[index].state = match status {
                AppCommandStatus::Accepted => SendState::Accepted,
                AppCommandStatus::Settled => SendState::Settled,
                _ => SendState::Rejected,
            };
            self.sends[index].optimistic = false;
            self.sends[index].outcome_unknown = false;
            if self.sends[index].state == SendState::Rejected {
                self.sends[index].interrupt_after_send = false;
            }
        }
        if let Some(message_id) = handle.message_id.as_deref().filter(|id| !id.is_empty()) {
            // A history page may already contain the committed message while
            // the optimistic bubble is still pending. Renaming the bubble in
            // place would then render the same message twice, so adopt the
            // authoritative row and drop the local duplicate.
            let already_committed = self
                .timeline
                .iter()
                .any(|item| item.item_id == message_id && !is_optimistic(item));
            if already_committed {
                self.timeline
                    .retain(|item| item.client_id.as_deref() != Some(client_id));
            } else {
                let newest_committed = self
                    .timeline
                    .iter()
                    .filter(|item| !is_optimistic(item))
                    .map(|item| item.authored_at_unix_ms)
                    .max();
                if let Some(item) = self
                    .timeline
                    .iter_mut()
                    .find(|item| item.client_id.as_deref() == Some(client_id))
                {
                    item.item_id = message_id.to_owned();
                    item.state = ItemState::Committed;
                    item.client_id = None;
                    item.operation_id = None;
                    // The local send clock can trail timestamps the Host
                    // authored for earlier rows. A just-accepted message is the
                    // newest row, so it must not jump ahead of them; the
                    // authoritative committed timestamp restores its final
                    // position when the echo arrives.
                    if let Some(newest_committed) = newest_committed {
                        item.authored_at_unix_ms = item.authored_at_unix_ms.max(newest_committed);
                    }
                    crate::app_state::timeline::resort(&mut self.timeline);
                }
            }
        } else if status == AppCommandStatus::Rejected {
            if let Some(item) = self
                .timeline
                .iter_mut()
                .find(|item| item.client_id.as_deref() == Some(client_id))
            {
                item.state = ItemState::Failed;
            }
        } else if status == AppCommandStatus::Uncertain {
            if let Some(item) = self
                .timeline
                .iter_mut()
                .find(|item| item.client_id.as_deref() == Some(client_id))
            {
                item.state = ItemState::Uncertain;
            }
        } else if delivery == Some(AppDeliveryChoice::Queue)
            && matches!(
                status,
                AppCommandStatus::Accepted | AppCommandStatus::Settled
            )
        {
            self.timeline
                .retain(|item| item.client_id.as_deref() != Some(client_id));
        }
        let accepted_turn = matches!(
            status,
            AppCommandStatus::Accepted | AppCommandStatus::Settled
        ) && delivery != Some(AppDeliveryChoice::Queue);
        if accepted_turn && !failed {
            self.claim_turn(index);
        }
        // A settled command is already the newest submission's outcome. Any
        // receipt that arrives later belongs to an older concurrent send (a
        // newer send resets the banner in begin_send), so only the newest
        // submission may revise it.
        if newest && self.command.status != AppCommandStatus::Settled {
            self.command = AppCommandView {
                status,
                command_id: Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
                request_id: Some(handle.request_id.clone()).filter(|id| !id.is_empty()),
                message_id: handle.message_id.clone(),
                delivery,
                error: None,
                reply_error: None,
            };
        }
        self.bump();
    }

    pub(crate) fn set_send_operation_id(&mut self, client_id: &str, operation_id: String) {
        if operation_id.is_empty() {
            return;
        }
        if self.command.request_id.is_none() {
            self.command.request_id = Some(operation_id.clone());
        }
        if let Some(index) = self.send_index(client_id) {
            self.sends[index].operation_id = Some(operation_id.clone());
        }
        if let Some(item) = self
            .timeline
            .iter_mut()
            .find(|item| item.client_id.as_deref() == Some(client_id))
        {
            item.operation_id = Some(operation_id);
        }
    }

    pub(crate) fn apply_recovered_receipt(&mut self, operation_id: &str, handle: &CommandHandle) {
        let target_op = if !operation_id.is_empty() {
            Some(operation_id)
        } else if !handle.request_id.is_empty() {
            Some(handle.request_id.as_str())
        } else {
            None
        };
        let client_id = target_op.and_then(|op| {
            self.sends
                .iter()
                .filter(|send| send.state == SendState::Queued)
                .find(|send| send.operation_id.as_deref() == Some(op))
                .map(|send| send.id.clone())
                .or_else(|| {
                    self.timeline
                        .iter()
                        .rev()
                        .find(|item| {
                            is_optimistic(item) && item.operation_id.as_deref() == Some(op)
                        })
                        .and_then(|item| item.client_id.clone())
                })
        });
        if let Some(client_id) = client_id {
            self.apply_send_receipt(&client_id, handle);
        } else {
            self.apply_command_receipt(handle);
        }
    }

    pub(crate) fn command_view(&self) -> &AppCommandView {
        &self.command
    }

    pub(crate) fn apply_command_receipt(&mut self, handle: &CommandHandle) {
        self.command = AppCommandView {
            status: command_status(handle.status),
            command_id: Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
            request_id: Some(handle.request_id.clone()).filter(|id| !id.is_empty()),
            message_id: handle.message_id.clone(),
            delivery: self.command.delivery,
            error: command_handle_failure(handle),
            reply_error: None,
        };
        self.bump();
    }

    fn claim_command_owner(&mut self, kind: CommandOwnerKind) -> u64 {
        self.next_command_seq = self.next_command_seq.wrapping_add(1);
        let token = self.next_command_seq;
        self.command_owner_seq = token;
        self.command_owner_kind = kind;
        token
    }

    /// Claim local banner ownership for a non-send auxiliary command
    /// (approval/question/queue action) before its RPC is dispatched. Returns
    /// the owner token its receipt/failure must present to update the banner.
    pub(crate) fn begin_auxiliary_command(&mut self) -> u64 {
        self.next_command_seq = self.next_command_seq.wrapping_add(1);
        let token = self.next_command_seq;
        // A non-send receipt may own the shared banner only when no send or
        // interrupt currently owns it in flight. When one is active, the
        // auxiliary action still gets a token (and still removes its approval/
        // question row on success), but its receipt/failure must not replace
        // the active send/interrupt banner.
        let banner_busy = self.interrupting
            || matches!(self.command.status, AppCommandStatus::Submitted)
            || self
                .sends
                .iter()
                .any(|send| matches!(send.state, SendState::Queued) || send.receipt_pending);
        if !banner_busy {
            self.command_owner_seq = token;
            self.command_owner_kind = CommandOwnerKind::Auxiliary;
        }
        token
    }

    /// Whether `token` still owns a non-send auxiliary banner update.
    fn auxiliary_owner_matches(&self, token: u64) -> bool {
        self.command_owner_kind == CommandOwnerKind::Auxiliary && self.command_owner_seq == token
    }

    /// Apply an auxiliary receipt only while `token` still owns the banner.
    /// A send or interrupt that claimed ownership after this auxiliary action
    /// began is newer information and keeps its banner.
    pub(crate) fn apply_auxiliary_receipt(&mut self, token: u64, handle: &CommandHandle) -> bool {
        if !self.auxiliary_owner_matches(token) {
            return false;
        }
        self.command = AppCommandView {
            status: command_status(handle.status),
            command_id: Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
            request_id: Some(handle.request_id.clone()).filter(|id| !id.is_empty()),
            message_id: handle.message_id.clone(),
            delivery: self.command.delivery,
            error: command_handle_failure(handle),
            reply_error: None,
        };
        self.bump();
        true
    }

    /// Apply an auxiliary failure only while `token` still owns the banner.
    /// Never clears `interrupting`: only the interrupt RPC owns that flag.
    pub(crate) fn fail_auxiliary_command(&mut self, token: u64, error: &AppError) -> bool {
        if !self.auxiliary_owner_matches(token) {
            return false;
        }
        self.command.status = if matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout)
        {
            AppCommandStatus::Uncertain
        } else {
            AppCommandStatus::Rejected
        };
        self.command.error = Some(error.clone());
        self.bump();
        true
    }

    /// Failure of the interrupt RPC itself: only this path clears
    /// `interrupting`, and it only replaces the banner while the interrupt
    /// still owns it (a newer send that started meanwhile keeps its banner).
    pub(crate) fn fail_interrupt_command(&mut self, error: &AppError) {
        self.interrupting = false;
        if self.command_owner_kind == CommandOwnerKind::Interrupt {
            self.command.status =
                if matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout) {
                    AppCommandStatus::Uncertain
                } else {
                    AppCommandStatus::Rejected
                };
            self.command.error = Some(error.clone());
        }
        self.bump();
    }

    /// Insert the canonical recovered reply and clear any unread marker.
    pub(crate) fn apply_recovered_reply(&mut self, message: &ConversationMessage) {
        insert_committed(&mut self.timeline, item_from_message(message, None));
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.command.reply_error = None;
        self.bump();
    }

    /// Record that the send settled but its exact reply content was unreadable.
    pub(crate) fn set_reply_error(&mut self, error: AppError) {
        self.command.reply_error = Some(error);
        self.bump();
    }

    pub(crate) fn fail_send(&mut self, client_id: &str, error: &AppError) {
        let terminal = !matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout);
        // Only a submission still awaiting its receipt may fail. An older
        // failure that arrives after the Host accepted the submission owns a
        // finished entry, so it changes neither the row nor the banner.
        let Some(index) = self.send_index(client_id) else {
            return;
        };
        self.sends[index].receipt_pending = false;
        if self.sends[index].state != SendState::Queued {
            return;
        }
        if terminal {
            self.sends[index].state = SendState::Failed;
            self.sends[index].optimistic = false;
            self.sends[index].interrupt_after_send = false;
            self.sends[index].outcome_unknown = false;
        } else {
            // The command lane failed without proving whether the Host applied
            // the send (`Timeout`/`UnknownResult`). No receipt is pending, so
            // this row must not own the deferred-stop gate as if one were still
            // coming; a Stop now dispatches immediately, while an already-armed
            // pre-timeout stop stays claimable once accepted proof lands.
            self.sends[index].outcome_unknown = true;
        }
        let newest = self.is_newest_submission(client_id);
        if let Some(item) = self
            .timeline
            .iter_mut()
            .find(|item| item.client_id.as_deref() == Some(client_id))
        {
            if item.state != ItemState::Committed {
                item.state = if terminal {
                    ItemState::Failed
                } else {
                    ItemState::Uncertain
                };
            }
        }
        // Only the newest submission and an unsettled banner may take the
        // failure; an older concurrent send must not replace them.
        if newest && self.command.status != AppCommandStatus::Settled {
            self.command.status = if terminal {
                AppCommandStatus::Rejected
            } else {
                AppCommandStatus::Uncertain
            };
            self.command.error = Some(error.clone());
        }
        self.bump();
    }

    /// A quota block stopped this submission. The attempt fails with the typed
    /// quota error, `restore_text` returns as the draft when the caller still
    /// owns it (unless the user has already typed something newer) and the
    /// retry time is exposed. A resend passes `None`: its text comes from a
    /// failed row, and the controller decides whether it also needs the draft.
    pub(crate) fn fail_send_quota(
        &mut self,
        client_id: &str,
        error: &AppError,
        retry_at_unix_ms: Option<u64>,
        restore_text: Option<&str>,
    ) {
        self.fail_send(client_id, error);
        if let Some(text) = restore_text {
            if self.draft.is_none() {
                self.set_draft(Some(text.to_owned()));
            }
        }
        self.quota = Some(QuotaState { retry_at_unix_ms });
        self.bump();
    }

    #[cfg(test)]
    pub(crate) fn fail_command(&mut self, error: &AppError) {
        // Legacy/general failure helper: never clears `interrupting`; only
        // `fail_interrupt_command` owns that flag.
        self.command.status = if matches!(error.code, ErrorCode::UnknownResult | ErrorCode::Timeout)
        {
            AppCommandStatus::Uncertain
        } else {
            AppCommandStatus::Rejected
        };
        self.command.error = Some(error.clone());
        self.bump();
    }

    pub(crate) fn command_status(&self) -> AppCommandStatus {
        self.command.status
    }

    // -- approvals and questions -------------------------------------------

    pub(crate) fn approval(&self, approval_id: &str) -> Option<&ApprovalInfo> {
        self.approvals
            .iter()
            .find(|approval| approval.approval_id == approval_id)
    }

    /// Retire the exact approval version that was just decided.
    ///
    /// The cached prompt may already be a newer re-ask carrying the same
    /// `approval_id` with a bumped version. Retiring by id alone would delete
    /// that newer prompt, and recording its version as resolved would filter
    /// every later delivery: the agent would stay blocked on a card that can
    /// never come back until the conversation is reopened.
    pub(crate) fn remove_approval(&mut self, approval_id: &str, version: i64) -> bool {
        let before = self.approvals.len();
        self.approvals.retain(|approval| {
            !(approval.approval_id == approval_id && approval.version == version)
        });
        let removed = before != self.approvals.len();
        let newly_resolved = !self
            .resolved_approvals
            .iter()
            .any(|(id, resolved)| id == approval_id && *resolved >= version);
        if newly_resolved {
            self.resolved_approvals
                .push((approval_id.to_owned(), version));
        }
        if removed {
            self.bump();
        }
        // The answered version is resolved even when a newer re-ask had already
        // replaced the cached prompt, so the caller's success path is still true.
        removed || newly_resolved
    }

    pub(crate) fn question_batch(&self, batch_id: &str) -> Option<QuestionBatchInfo> {
        self.questions
            .batches
            .iter()
            .find(|batch| batch.batch_id == batch_id)
            .cloned()
    }

    /// Retire the exact question-batch version that was just answered or
    /// cancelled. See [`Self::remove_approval`] for why the version is required.
    pub(crate) fn remove_question(&mut self, batch_id: &str, version: u64) -> bool {
        let before = self.questions.batches.len();
        self.questions
            .batches
            .retain(|batch| !(batch.batch_id == batch_id && batch.version == version));
        let removed = before != self.questions.batches.len();
        let newly_resolved = !self
            .resolved_questions
            .iter()
            .any(|(id, resolved)| id == batch_id && *resolved >= version);
        if newly_resolved {
            self.resolved_questions.push((batch_id.to_owned(), version));
        }
        if removed {
            self.bump();
        }
        removed || newly_resolved
    }

    fn approval_resolved(&self, approval_id: &str, version: i64) -> bool {
        self.resolved_approvals
            .iter()
            .any(|(id, resolved)| id == approval_id && *resolved >= version)
    }

    fn question_resolved(&self, batch_id: &str, version: u64) -> bool {
        self.resolved_questions
            .iter()
            .any(|(id, resolved)| id == batch_id && *resolved >= version)
    }

    pub(crate) fn replace_approvals(&mut self, approvals: Vec<ApprovalInfo>) {
        self.approvals = approvals
            .into_iter()
            .filter(|approval| !self.approval_resolved(&approval.approval_id, approval.version))
            .collect();
        self.approvals_loaded = true;
        self.bump();
    }

    pub(crate) fn replace_questions(&mut self, mut questions: QuestionView) {
        questions
            .batches
            .retain(|batch| !self.question_resolved(&batch.batch_id, batch.version));
        self.questions = questions;
        self.bump();
    }

    /// Seed a scenario with already-known approvals.
    pub(crate) fn seed_approvals(&mut self, approvals: Vec<ApprovalInfo>) {
        self.approvals = approvals;
        self.approvals_loaded = true;
        self.bump();
    }

    /// Seed a scenario with an already-known question facet.
    pub(crate) fn seed_questions(&mut self, questions: QuestionView) {
        self.questions = questions;
        self.bump();
    }

    /// Seed a scenario with the terminal phase of its last finished turn.
    pub(crate) fn seed_last_turn_phase(&mut self, phase: Option<SessionActivityPhase>) {
        if self.last_turn_phase != phase {
            self.last_turn_phase = phase;
            self.bump();
        }
    }

    /// Committed user message ids currently visible as this lifecycle's
    /// baseline, bounded to the newest window. `None` while no baseline has
    /// installed yet, so a submission cannot mistake unknown older history for
    /// proof of its own commit.
    ///
    /// The boolean reports whether that snapshot covers the *complete*
    /// session history: it requires both that every visible committed user
    /// message fits the window and that the window was installed from an
    /// authoritative complete online history view (`baseline_covers_history`).
    /// A bounded first page or a cached subset is therefore reported as
    /// windowed, because an older same-text message may still be unloaded.
    pub(crate) fn baseline_user_messages(&self) -> Option<(Vec<String>, bool)> {
        if !self.baseline_established {
            return None;
        }
        const BASELINE_USER_WINDOW: usize = 64;
        let ids: Vec<String> = self
            .timeline
            .iter()
            .filter(|item| !is_optimistic(item) && item.role == ItemRole::User)
            .map(|item| item.item_id.clone())
            .collect();
        let start = ids.len().saturating_sub(BASELINE_USER_WINDOW);
        let complete = start == 0 && self.baseline_covers_history;
        Some((ids[start..].to_vec(), complete))
    }

    /// Whether a live committed echo already settled this submission while its
    /// command receipt was still outstanding.
    pub(crate) fn send_settled_by_commit(&self, client_id: &str) -> bool {
        self.sends
            .iter()
            .any(|send| send.id == client_id && matches!(send.state, SendState::Settled))
    }

    pub(crate) fn sync_client_counter(&mut self, min_sequence: u64) {
        self.client_counter = self.client_counter.max(min_sequence);
    }

    pub(crate) fn send_sequence(&self, client_id: &str) -> u64 {
        self.send_index(client_id)
            .map(|index| self.sends[index].sequence)
            .unwrap_or(self.client_counter)
    }

    /// Reconcile the open conversation with outbox entries that a committed
    /// message proof retired.
    ///
    /// A committed user message is proof for its own submission regardless of
    /// whether the local row was still pending, hydrated from disk, or had been
    /// marked failed/uncertain by a flaky command lane. This heals both lanes
    /// in one transition:
    /// - a hydrated or optimistic bubble for the submission is replaced by (or
    ///   dropped in favor of) the committed row, so history never shows a
    ///   permanent Pending or phantom Failed/Uncertain duplicate;
    /// - the tracked send settles and, when it is the newest submission, the
    ///   command banner converges to Settled instead of staying Rejected or
    ///   Uncertain;
    /// - the committed item is present exactly once and re-sorted to its
    ///   authored position.
    pub(crate) fn reconcile_outbox_commits(
        &mut self,
        retired: &[crate::app_state::stores::outbox::RetiredOutboxEntry],
        committed_messages: &[ConversationMessage],
    ) {
        let mut changed = false;
        let mut timeline_changed = false;
        for retired in retired {
            let entry = &retired.entry;
            let Some(message) = committed_messages
                .iter()
                .find(|message| message.message_id == retired.committed_message_id)
            else {
                continue;
            };
            let committed_item = item_from_message(message, None);
            let committed_id = committed_item.item_id.clone();
            let has_committed = self
                .timeline
                .iter()
                .any(|item| !is_optimistic(item) && item.item_id == committed_id);
            if let Some(position) = self
                .timeline
                .iter()
                .position(|item| item.client_id.as_deref() == Some(entry.client_id.as_str()))
            {
                if has_committed {
                    self.timeline.remove(position);
                } else {
                    let mut replacement = committed_item.clone();
                    replacement.client_id = None;
                    replacement.operation_id = None;
                    self.timeline[position] = replacement;
                    crate::app_state::timeline::resort(&mut self.timeline);
                }
                changed = true;
                timeline_changed = true;
            } else if !has_committed {
                crate::app_state::timeline::insert_committed(&mut self.timeline, committed_item);
                changed = true;
                timeline_changed = true;
            }
            let Some(index) = self.send_index(&entry.client_id) else {
                continue;
            };
            if matches!(
                self.sends[index].state,
                SendState::Queued | SendState::Failed | SendState::Rejected
            ) {
                self.sends[index].state = SendState::Settled;
                self.sends[index].receipt_pending = false;
                self.sends[index].outcome_unknown = false;
                changed = true;
            }
            if self.sends[index].optimistic {
                self.sends[index].optimistic = false;
                changed = true;
            }
            let newest = self.is_newest_submission(&entry.client_id);
            let delivery = Some(self.sends[index].delivery);
            let operation_id = self.sends[index].operation_id.clone();
            self.claim_turn(index);
            if newest && self.command.status != AppCommandStatus::Settled {
                self.command = AppCommandView {
                    status: AppCommandStatus::Settled,
                    command_id: self.command.command_id.clone(),
                    request_id: self.command.request_id.clone().or(operation_id),
                    message_id: self
                        .command
                        .message_id
                        .clone()
                        .or_else(|| Some(committed_id.clone())),
                    delivery: delivery.or(self.command.delivery),
                    error: None,
                    reply_error: self.command.reply_error.clone(),
                };
                changed = true;
            }
        }
        if timeline_changed {
            self.timeline_revision = self.timeline_revision.wrapping_add(1);
        }
        if changed {
            self.bump();
        }
    }

    /// Re-project durable outbox entries belonging to the just-opened session
    /// into this viewport's `sends`, `timeline`, and `command` state so closing
    /// and reopening a conversation never loses in-flight or failed
    /// submissions.
    pub(crate) fn hydrate_outbox_entries(
        &mut self,
        entries: &[crate::app_state::stores::outbox::OutboxEntry],
    ) {
        if entries.is_empty() {
            return;
        }
        let mut changed = false;
        let mut bubble_added = false;
        for entry in entries {
            self.client_counter = self.client_counter.max(entry.sequence);
            if self.sends.iter().any(|send| send.id == entry.client_id) {
                continue;
            }
            // A carried deferred stop owns the stop decision for this send, but
            // the in-flight submission itself must still project its pending
            // bubble/send row after switch-back. Hydrate it as ordinary
            // optimistic state without re-arming a second stop flag so the
            // carried entry remains the single stop owner.
            let carried_owned = self.carried_deferred_stops.iter().any(|carried| {
                carried.session == entry.session && carried.client_id == entry.client_id
            });
            let (state, receipt_pending, optimistic) = match &entry.state {
                crate::app_state::stores::outbox::OutboxState::Sending => (
                    SendState::Queued,
                    true,
                    entry.delivery != AppDeliveryChoice::Queue,
                ),
                crate::app_state::stores::outbox::OutboxState::Accepted { .. } => {
                    (SendState::Accepted, false, false)
                }
                crate::app_state::stores::outbox::OutboxState::Uncertain { .. } => {
                    (SendState::Queued, false, false)
                }
                crate::app_state::stores::outbox::OutboxState::Failed { .. } => {
                    (SendState::Failed, false, false)
                }
            };
            self.sends.push(Send {
                id: entry.client_id.clone(),
                sequence: entry.sequence,
                operation_id: Some(entry.operation_id.clone()),
                text: entry.text.clone(),
                delivery: entry.delivery,
                interrupt_after_send: entry.interrupt_after_send && !carried_owned,
                receipt_pending,
                state,
                outcome_unknown: matches!(
                    entry.state,
                    crate::app_state::stores::outbox::OutboxState::Uncertain { .. }
                ),
                optimistic,
                owns_turn: false,
                attachments: entry.attachments.clone(),
            });
            if entry.projects_timeline_bubble()
                && !self
                    .timeline
                    .iter()
                    .any(|item| item.client_id.as_deref() == Some(entry.client_id.as_str()))
            {
                let mut item = optimistic_user_item_with_attachments(
                    &entry.client_id,
                    &entry.text,
                    &entry.attachments,
                    entry.created_at_unix_ms,
                );
                item.state = entry.timeline_item_state();
                item.operation_id = Some(entry.operation_id.clone());
                self.timeline.push(item);
                bubble_added = true;
            }
            if matches!(
                entry.state,
                crate::app_state::stores::outbox::OutboxState::Accepted { .. }
            ) && !entry.attachments.local_uploads.is_empty()
            {
                self.pending_sent_uploads
                    .extend(entry.attachments.local_uploads.iter().cloned());
            }
            changed = true;
        }
        if let Some(newest) = entries.last() {
            let (command_id, message_id, error) = match &newest.state {
                crate::app_state::stores::outbox::OutboxState::Sending => (None, None, None),
                crate::app_state::stores::outbox::OutboxState::Accepted {
                    command_id,
                    message_id,
                } => (command_id.clone(), message_id.clone(), None),
                crate::app_state::stores::outbox::OutboxState::Uncertain { command_id, error } => {
                    (command_id.clone(), None, error.clone())
                }
                crate::app_state::stores::outbox::OutboxState::Failed { error } => {
                    (None, None, Some(error.clone()))
                }
            };
            self.command = AppCommandView {
                status: newest.command_status(),
                command_id,
                request_id: Some(newest.operation_id.clone()),
                message_id,
                delivery: Some(newest.delivery),
                error,
                reply_error: None,
            };
        }
        if bubble_added {
            self.timeline_revision = self.timeline_revision.wrapping_add(1);
        }
        if changed {
            crate::app_state::timeline::resort(&mut self.timeline);
            self.bump();
        }
    }

    pub(crate) fn close(&mut self) {
        // A closed conversation owns no further interrupt target; pending
        // carried stops are dropped with the transient send rows.
        self.carried_deferred_stops.clear();
        self.open_generation = self.open_generation.wrapping_add(1);
        self.approvals_loaded = false;
        self.paused = false;
        self.session = None;
        self.status = LoadStatus::Idle;
        self.error = None;
        self.availability = ConversationAvailability::Live;
        self.agent_name = None;
        self.agent_origin = None;
        self.capabilities = None;
        self.turn = Turn::default();
        self.sends.clear();
        self.interrupting = false;
        self.selected_delivery = None;
        self.timeline.clear();
        self.preview = LivePreview::default();
        self.draft = None;
        self.completion = None;
        self.completion_catalog.clear();
        self.completion_can_browse_host = false;
        self.draft_local_uploads.clear();
        self.draft_cursor_utf16 = None;
        self.draft_remote_refs.clear();
        self.pending_sent_uploads.clear();
        self.queue = None;
        self.queue_status = LoadStatus::Idle;
        self.queue_error = None;
        self.queue_fence.invalidate();
        self.queue_read_epoch = self.queue_read_epoch.wrapping_add(1);
        self.queue_pending_mutations.clear();
        self.queue_mutation_base = None;
        self.approvals.clear();
        self.approvals_loaded = false;
        self.questions = QuestionView::loading();
        self.resolved_approvals.clear();
        self.resolved_questions.clear();
        self.command = AppCommandView::default();
        self.command_owner_kind = CommandOwnerKind::None;
        self.quota = None;
        self.history = HistoryView::default();
        self.history_continuation = None;
        self.history_projection = None;
        self.older_history_request = None;
        self.history_availability = HistoryAvailability::Available;
        self.history_aligned = false;
        self.baseline_established = false;
        self.baseline_covers_history = false;
        self.timeline_revision = self.timeline_revision.wrapping_add(1);
        self.hydrated_attachment_key = None;
        self.display_reconcile_key = None;
        self.watch = WatchView::default();
        self.wait = WaitView::default();
        self.activity = None;
        self.last_turn_phase = None;
        self.bump();
    }

    /// Mark one native wait active; the wait id is informational.
    pub(crate) fn begin_wait(&mut self, wait_id: Option<String>) {
        self.wait = WaitView {
            phase: WaitPhase::Waiting,
            wait_id,
        };
        self.bump();
    }

    /// Finish the active wait with its terminal phase.
    pub(crate) fn finish_wait(&mut self, phase: WaitPhase) {
        if phase == WaitPhase::Cancelled && self.wait.phase != WaitPhase::Waiting {
            return;
        }
        self.wait = WaitView {
            phase,
            wait_id: None,
        };
        self.bump();
    }
}

pub(crate) fn availability_for_error(error: &AppError) -> ConversationAvailability {
    match error.code {
        ErrorCode::HostOffline | ErrorCode::NotPaired => ConversationAvailability::HostOffline,
        ErrorCode::Conflict | ErrorCode::InstanceUnavailable | ErrorCode::Unavailable => {
            ConversationAvailability::AgentOffline
        }
        _ => ConversationAvailability::Unavailable,
    }
}

fn availability_for_history_code(code: &str) -> ConversationAvailability {
    // Transport-class codes are classified only by HistoryUnavailability so a
    // new code cannot drift between the observation and conversation layers.
    if HistoryUnavailability::from_code(code) == HistoryUnavailability::Transport {
        return ConversationAvailability::HostOffline;
    }
    match code {
        "conflict" | "instance_unavailable" | "agent_offline" | "unavailable" => {
            ConversationAvailability::AgentOffline
        }
        "authority_closed" | "session_deleted" => ConversationAvailability::SessionDeleted,
        _ => ConversationAvailability::Unavailable,
    }
}

pub(crate) fn command_status(status: OnlineStatus) -> AppCommandStatus {
    match status {
        OnlineStatus::Succeeded => AppCommandStatus::Settled,
        OnlineStatus::HostAccepted | OnlineStatus::Received => AppCommandStatus::Accepted,
        OnlineStatus::Failed | OnlineStatus::Rejected | OnlineStatus::HostOffline => {
            AppCommandStatus::Rejected
        }
        _ => AppCommandStatus::Uncertain,
    }
}

/// Map one command receipt to the failure a shell should surface.
///
/// This is the single rule for both the store's command projection and the
/// controller's returned error: accepted/settled receipts succeed, rejected
/// receipts carry the Host's failure kind, and uncertain/unknown receipts stay
/// recoverable as an unknown result.
pub(crate) fn command_handle_failure(handle: &CommandHandle) -> Option<AppError> {
    match command_status(handle.status) {
        AppCommandStatus::Accepted | AppCommandStatus::Settled => None,
        AppCommandStatus::Rejected => Some(AppError::new(match handle.status {
            OnlineStatus::HostOffline => ErrorCode::HostOffline,
            _ => ErrorCode::HostRejected,
        })),
        AppCommandStatus::Uncertain | AppCommandStatus::Idle | AppCommandStatus::Submitted => {
            Some(AppError::new(ErrorCode::UnknownResult))
        }
    }
}

/// Project one command receipt without a send-specific delivery choice.
pub(crate) fn command_view(handle: &CommandHandle) -> AppCommandView {
    AppCommandView {
        status: command_status(handle.status),
        command_id: Some(handle.command_id.clone()).filter(|id| !id.is_empty()),
        request_id: Some(handle.request_id.clone()).filter(|id| !id.is_empty()),
        message_id: handle.message_id.clone(),
        delivery: None,
        error: None,
        reply_error: None,
    }
}

fn approval_info(approval: &Approval) -> ApprovalInfo {
    ApprovalInfo {
        approval_id: approval.approval_id.clone(),
        session_id: approval.session_id.clone(),
        tool_name: approval.tool_name.clone(),
        call_id: approval.call_id.clone(),
        reason: approval.reason.clone(),
        digest: approval.digest.clone(),
        version: approval.version,
        expires_at_unix_ms: approval.expires_at_unix_ms,
        state: approval.state.as_str_name().to_owned(),
        decision: approval.decision.as_str_name().to_owned(),
        instance_id: approval.instance_id.clone(),
        review_action: approval.review_action.clone(),
        review_target: approval.review_target.clone(),
        review_impact: approval.review_impact.clone(),
        review_availability: approval.review_availability.clone(),
    }
}

fn approval_item(approval: &ApprovalInfo) -> ApprovalItem {
    ApprovalItem {
        approval_id: approval.approval_id.clone(),
        session_id: approval.session_id.clone(),
        tool_name: approval.tool_name.clone(),
        call_id: approval.call_id.clone(),
        reason: approval.reason.clone(),
        version: approval.version,
        expires_at_unix_ms: approval.expires_at_unix_ms,
        state: approval.state.clone(),
        decision: approval.decision.clone(),
        instance_id: approval.instance_id.clone(),
        review_action: approval.review_action.clone(),
        review_target: approval.review_target.clone(),
        review_impact: approval.review_impact.clone(),
        review_availability: approval.review_availability.clone(),
        actionable: approval
            .state
            .eq_ignore_ascii_case("APPROVAL_STATE_PENDING"),
    }
}

fn question_freshness(freshness: CoreFreshness) -> AppQuestionFreshness {
    match freshness {
        CoreFreshness::Loading => AppQuestionFreshness::Loading,
        CoreFreshness::Current => AppQuestionFreshness::Current,
        CoreFreshness::Stale => AppQuestionFreshness::Stale,
        CoreFreshness::Unavailable => AppQuestionFreshness::Unavailable,
        CoreFreshness::Unsupported => AppQuestionFreshness::Unsupported,
    }
}

fn questions_view(view: &QuestionView) -> AppQuestionsView {
    AppQuestionsView {
        freshness: question_freshness(view.freshness),
        error: view.error.as_deref().map(AppError::from_code),
        batches: view
            .batches
            .iter()
            .map(|batch| AppQuestionBatchView {
                batch_id: batch.batch_id.clone(),
                phase: batch.phase.clone(),
                answerable: batch.answerable,
                can_cancel: batch.answerable
                    && !batch.content_unavailable
                    && batch.phase.eq_ignore_ascii_case("QUESTION_OPEN"),
                content_unavailable: batch.content_unavailable,
                questions: batch
                    .questions
                    .iter()
                    .map(|item| AppQuestionItemView {
                        id: item.id.clone(),
                        question: item.question.clone(),
                        detail: item.detail.clone(),
                        header: item.header.clone(),
                        options: item
                            .options
                            .iter()
                            .map(|option| AppQuestionOptionView {
                                label: option.label.clone(),
                                description: option.description.clone(),
                            })
                            .collect(),
                        multi_select: item.multi_select,
                    })
                    .collect(),
                guard_token: question_guard_token(batch),
            })
            .collect(),
    }
}

/// Derive one opaque token from the exact batch guard fields Core sends when
/// answering or cancelling (`session_id`, `batch_id`, `source_epoch`, `version`,
/// `phase`, `answerable`, `content_unavailable` and `digest`). Length-prefixing
/// keeps arbitrary identifiers unambiguous while remaining deterministic.
fn question_guard_token(batch: &QuestionBatchInfo) -> String {
    let mut material = Vec::new();
    for field in [
        batch.session_id.as_str(),
        batch.batch_id.as_str(),
        batch.source_epoch.as_str(),
        batch.phase.as_str(),
    ] {
        material.extend_from_slice(&(field.len() as u64).to_be_bytes());
        material.extend_from_slice(field.as_bytes());
    }
    material.extend_from_slice(&batch.version.to_be_bytes());
    material.push(u8::from(batch.answerable));
    material.push(u8::from(batch.content_unavailable));
    material.extend_from_slice(&(batch.digest.len() as u64).to_be_bytes());
    material.extend_from_slice(&batch.digest);
    crate::util::sha256_hex(&material)
}

fn queue_action(label: &str) -> Option<QueueItemAction> {
    let upper = label.to_ascii_uppercase();
    if upper.contains("PROMOTE") {
        Some(QueueItemAction::Promote)
    } else if upper.contains("REMOVE") {
        Some(QueueItemAction::Remove)
    } else if upper.contains("EDIT") {
        Some(QueueItemAction::Edit)
    } else {
        None
    }
}

fn completion_snapshot(
    detected: &DetectedTrigger,
    items: Vec<AppCompletionItem>,
    can_browse_host: bool,
    status: AppCompletionStatus,
) -> ComposerCompletionSnapshot {
    ComposerCompletionSnapshot {
        trigger: detected.kind,
        query: detected.query.clone(),
        replace_start_utf16: detected.start_utf16,
        replace_end_utf16: detected.end_utf16,
        status,
        items,
        can_browse_host,
    }
}

/// Project one committed draft value; an empty draft is `None`.
fn projected_draft(text: &str) -> Option<String> {
    (!text.is_empty()).then(|| text.to_owned())
}

fn queue_view(queue: &PendingQueue) -> QueueView {
    QueueView {
        available: queue.available,
        running: queue.running,
        items: queue
            .items
            .iter()
            .map(|item| {
                let mut text = Vec::new();
                let mut attachments = Vec::new();
                for block in &item.blocks {
                    match block {
                        crate::api::PendingQueueBlock::Text { text: value } => {
                            text.push(value.clone());
                        }
                        crate::api::PendingQueueBlock::Attachment {
                            media_type,
                            name,
                            size,
                            available,
                        } => attachments.push(AttachmentSummary {
                            media_type: media_type.clone(),
                            name: name.clone(),
                            size: *size,
                            available: *available,
                        }),
                        crate::api::PendingQueueBlock::Unavailable => {}
                    }
                }
                QueueItemView {
                    item_id: item.item_id.clone(),
                    placement: item.placement.clone(),
                    delivery_id: item.delivery_id.clone(),
                    text: text.join("\n"),
                    attachment_count: attachments.len() as u32,
                    attachments,
                    actions: item
                        .actions
                        .iter()
                        .filter_map(|action| queue_action(action))
                        .collect(),
                }
            })
            .collect(),
    }
}

/// Map one display action back to the Core queue mutation.
pub(crate) fn core_queue_action(action: QueueItemAction) -> PendingQueueAction {
    match action {
        QueueItemAction::Edit => PendingQueueAction::Edit,
        QueueItemAction::Remove => PendingQueueAction::Remove,
        QueueItemAction::Promote => PendingQueueAction::Promote,
    }
}

/// Deterministic seeding entry point for scenario/preview fixtures.
impl ConversationStore {
    /// Project a seeded draft payload without touching the filesystem.
    pub(crate) fn seed_draft(
        &mut self,
        text: Option<String>,
        local_uploads: Vec<AppDraftLocalUpload>,
        remote_refs: Vec<AppDraftRemoteRef>,
    ) {
        self.draft = text.filter(|text| !text.is_empty());
        self.draft_local_uploads = local_uploads;
        self.draft_remote_refs = remote_refs;
        self.bump();
    }
}

#[cfg(test)]
#[path = "conversation_tests.rs"]
mod tests;
