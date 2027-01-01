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
        history.can_load_older =
            is_live && history.has_more && !history.loading && !history.window_capped;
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

    /// Project the persisted composer draft for the open session.
    pub(crate) fn set_draft(&mut self, text: Option<String>) {
        let text = text.filter(|text| !text.is_empty());
        if self.draft != text {
            self.draft = text;
            self.bump();
        }
    }

    pub(crate) fn clear_draft(&mut self) {
        self.set_draft(None);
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
            self.older_history_request.take()
        else {
            return false;
        };
        let projection_matches = self
            .history_projection
            .as_deref()
            .is_none_or(|projection| projection == page.projection);
        if active_token != token
            || self.history_continuation != expected_continuation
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
        self.history.loading = false;
        self.history.error = None;
        self.bump();
        true
    }

    pub(crate) fn fail_older_history(&mut self, token: u64, error: AppError) -> bool {
        let Some((active_token, _, _)) = self.older_history_request.take() else {
            return false;
        };
        if active_token != token {
            self.history.loading = false;
            return false;
        }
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
        self.begin_send_with_attachments(text, &SendAttachments::default(), now_unix_ms, delivery)
    }

    /// Insert the optimistic user bubble (including any pending attachments)
    /// and return its stable client id.
    pub(crate) fn begin_send_with_attachments(
        &mut self,
        text: &str,
        attachments: &SendAttachments,
        now_unix_ms: i64,
        delivery: AppDeliveryChoice,
    ) -> String {
        self.client_counter += 1;
        let new_id = format!("local-{}", self.client_counter);
        // A turn-starting submission begins a new activation; a queued one
        // waits behind the current turn and does not.
        if delivery != AppDeliveryChoice::Queue {
            self.last_turn_phase = None;
        }
        let queues_behind_running_turn = delivery == AppDeliveryChoice::Queue && self.running();
        let client_id = if queues_behind_running_turn {
            // Messages queued behind an active turn live in PendingQueueStrip;
            // never insert a transient optimistic bubble into the transcript.
            new_id
        } else if let Some(index) = self.timeline.iter().rposition(|item| {
            // Only a definitively failed bubble may be retried in place. A
            // pending or uncertain row still owns its own in-flight send, so
            // reusing it would alias two distinct submissions onto one bubble
            // and let the first receipt settle the second.
            item.state == ItemState::Failed
                && (text_of(item) == Some(text)
                    || (text.trim().is_empty() && text_of(item).is_none()))
        }) {
            // Retrying the same failed text reuses its optimistic row instead of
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
            if send.state == SendState::Queued || send.receipt_pending {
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
                if send.state == SendState::Queued && send.delivery != AppDeliveryChoice::Queue {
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
        if terminal && !failed {
            self.sends[index].state = match status {
                AppCommandStatus::Accepted => SendState::Accepted,
                AppCommandStatus::Settled => SendState::Settled,
                _ => SendState::Rejected,
            };
            self.sends[index].optimistic = false;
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

    pub(crate) fn remove_approval(&mut self, approval_id: &str) -> bool {
        let version = self
            .approvals
            .iter()
            .find(|approval| approval.approval_id == approval_id)
            .map(|approval| approval.version);
        let before = self.approvals.len();
        self.approvals
            .retain(|approval| approval.approval_id != approval_id);
        let removed = before != self.approvals.len();
        if removed {
            if let Some(version) = version {
                if !self
                    .resolved_approvals
                    .iter()
                    .any(|(id, resolved)| id == approval_id && *resolved >= version)
                {
                    self.resolved_approvals
                        .push((approval_id.to_owned(), version));
                }
            }
            self.bump();
        }
        removed
    }

    pub(crate) fn question_batch(&self, batch_id: &str) -> Option<QuestionBatchInfo> {
        self.questions
            .batches
            .iter()
            .find(|batch| batch.batch_id == batch_id)
            .cloned()
    }

    pub(crate) fn remove_question(&mut self, batch_id: &str) -> bool {
        let version = self
            .questions
            .batches
            .iter()
            .find(|batch| batch.batch_id == batch_id)
            .map(|batch| batch.version);
        let before = self.questions.batches.len();
        self.questions
            .batches
            .retain(|batch| batch.batch_id != batch_id);
        let removed = before != self.questions.batches.len();
        if removed {
            if let Some(version) = version {
                if !self
                    .resolved_questions
                    .iter()
                    .any(|(id, resolved)| id == batch_id && *resolved >= version)
                {
                    self.resolved_questions.push((batch_id.to_owned(), version));
                }
            }
            self.bump();
        }
        removed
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
    pub(crate) fn baseline_user_messages(&self) -> Option<Vec<String>> {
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
        Some(ids[start..].to_vec())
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
mod tests {
    use super::*;
    use crate::api::{
        PendingQueue, PendingQueueBlock, PendingQueueItem, QuestionBatchInfo, QuestionItemInfo,
        QuestionOptionInfo, QuestionStamp,
    };
    use crate::app_state::snapshot::{AppQuestionFreshness as ViewFreshness, PreviewKind};
    use crate::conversation::{
        content_block, Approval, ApprovalDecision, ApprovalState, ConversationMessage, MessageRole,
        SessionState, ToolActivity, ToolActivityId, ToolOutcome, ToolStage, ToolState,
    };

    fn session() -> SessionRef {
        SessionRef::new("host", "session")
    }

    fn key() -> crate::api::SessionKey {
        session().key()
    }

    fn event(payload: SessionEventPayload) -> SessionEvent {
        SessionEvent {
            session: key(),
            observation_id: "obs".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload,
        }
    }

    fn conversation(update: ViewUpdate) -> SessionEvent {
        event(SessionEventPayload::Conversation(update))
    }

    fn approval() -> Approval {
        Approval {
            approval_id: "approval-1".into(),
            session_id: "session".into(),
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            digest: vec![0; 32],
            version: 2,
            expires_at_unix_ms: 10,
            state: ApprovalState::Pending,
            decision: ApprovalDecision::Unspecified,
            instance_id: "agent".into(),
            review_action: "ls".into(),
            review_target: "dir".into(),
            review_impact: "read".into(),
            review_availability: "complete".into(),
        }
    }

    fn state(running: bool, approvals: Vec<Approval>) -> SessionState {
        SessionState {
            session: Some(key()),
            live_epoch: "epoch".into(),
            revision: 1,
            history_head: String::new(),
            projection_id: "projection".into(),
            run_phase: if running {
                RunPhase::Running
            } else {
                RunPhase::Idle
            },
            approvals,
            approvals_loaded: true,
        }
    }

    fn message(id: &str, text: &str, role: MessageRole, at: i64) -> ConversationMessage {
        ConversationMessage {
            message_id: id.into(),
            role,
            blocks: vec![crate::conversation::ContentBlock {
                block_id: format!("{id}-b"),
                content: Some(content_block::Content::Text(content_block::TextContent {
                    text: text.into(),
                })),
            }],
            authored_at_unix_ms: at,
            delivery_id: None,
        }
    }

    fn history_page(messages: Vec<ConversationMessage>, continuation: Option<&str>) -> HistoryPage {
        HistoryPage {
            source: HistorySource::Online,
            projection: "p".into(),
            complete: false,
            messages,
            activities: Vec::new(),
            continuation: continuation.map(|value| value.parse().expect("continuation")),
        }
    }

    fn opened() -> ConversationStore {
        let mut store = ConversationStore::default();
        store.open(&session());
        store.apply_capabilities(
            Some(SessionCapabilities {
                delivery_modes: vec!["ENQUEUE_AFTER_RUN".into(), "STEER".into()],
                interrupt: true,
                ..SessionCapabilities::default()
            }),
            false,
        );
        store
    }

    #[test]
    fn discard_local_item_removes_only_optimistic_rows() {
        let mut store = opened();
        let _ = store.begin_send("failed", 1, AppDeliveryChoice::Send);
        let item_id = store.snapshot().timeline[0].item_id.clone();
        store.discard_local_item(&item_id);
        assert!(store.snapshot().timeline.is_empty());

        store.timeline.push(item_from_message(
            &message("server-1", "committed", MessageRole::Assistant, 2),
            None,
        ));
        store.discard_local_item("server-1");
        assert_eq!(store.snapshot().timeline.len(), 1);
    }

    #[test]
    fn snapshot_projects_the_work_only_marker_without_folding_the_timeline() {
        let mut store = opened();
        let work_only = ConversationMessage {
            message_id: "work-1".into(),
            role: MessageRole::Assistant,
            blocks: vec![crate::conversation::ContentBlock {
                block_id: "work-1-r".into(),
                content: Some(content_block::Content::Reasoning(
                    content_block::ReasoningContent {
                        text: "checking".into(),
                    },
                )),
            }],
            authored_at_unix_ms: 2,
            delivery_id: None,
        };
        store.timeline.push(item_from_message(&work_only, None));
        store.timeline.push(item_from_message(
            &message("answer-1", "done", MessageRole::Assistant, 3),
            None,
        ));
        store
            .timeline
            .push(optimistic_user_item("local-1", "next", 4));

        let snapshot = store.snapshot();
        let markers: Vec<bool> = snapshot
            .timeline
            .iter()
            .map(|item| item.is_work_only)
            .collect();
        assert_eq!(
            markers,
            vec![true, false, false],
            "every snapshot item carries the pure classification"
        );
        assert_eq!(
            snapshot
                .timeline
                .iter()
                .map(|item| item.item_id.as_str())
                .collect::<Vec<_>>(),
            vec!["work-1", "answer-1", "local-1"],
            "the snapshot timeline keeps the raw unfolded order"
        );
    }

    #[test]
    fn connection_presentation_separates_sync_from_transport() {
        use crate::app_state::snapshot::SessionConnectionPresentation as Presentation;

        let mut store = opened();
        assert_eq!(
            store.snapshot().connection_presentation,
            Presentation::Syncing,
            "a live watch with no history baseline is still aligning"
        );
        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        assert_eq!(
            store.snapshot().connection_presentation,
            Presentation::Syncing,
            "the watch baseline alone does not finish history alignment"
        );

        let mut page = history_page(vec![message("m1", "hi", MessageRole::Assistant, 1)], None);
        page.complete = true;
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            crate::api::HistorySnapshot {
                page,
                continuity: crate::api::HistoryContinuity::Replacement,
            },
        )));
        assert_eq!(
            store.snapshot().connection_presentation,
            Presentation::Healthy { agent_count: None },
            "installing the authoritative history baseline finishes the sync"
        );

        store.pause();
        assert_eq!(
            store.snapshot().connection_presentation,
            Presentation::Reconnecting,
            "a paused page reports the transport layer, not syncing"
        );

        assert!(store.begin_reconnect_with_transport(true).is_some());
        assert_eq!(
            store.snapshot().connection_presentation,
            Presentation::Syncing,
            "resuming over an already-connected transport skips Reconnecting and enters Syncing directly"
        );
    }

    #[test]
    fn an_unloaded_conversation_does_not_advertise_older_history() {
        let mut store = ConversationStore::default();
        store.open(&session());
        let snapshot = store.snapshot();
        // No page (and therefore no continuation) exists yet, so the shell
        // must not render an actionable "load older" affordance.
        assert!(!snapshot.history.has_more);
        assert!(!snapshot.history.can_load_older);
    }

    #[test]
    fn open_and_close_reset_the_projection() {
        let mut store = opened();
        assert_eq!(store.snapshot().status, LoadStatus::Loading);
        assert!(store.snapshot().watch.live);
        store.begin_send("hello", 5, AppDeliveryChoice::Queue);
        store.close();
        let snapshot = store.snapshot();
        assert!(snapshot.session.is_none());
        assert!(snapshot.timeline.is_empty());
        assert_eq!(snapshot.status, LoadStatus::Idle);
        assert!(!snapshot.watch.live);
        assert_eq!(store.session(), None);
        assert_eq!(store.capabilities(), None);
        assert!(!store.running());
    }

    #[test]
    fn state_updates_running_and_approvals() {
        let mut store = opened();
        let deltas = store.apply_event(&conversation(ViewUpdate::State(state(
            true,
            vec![approval()],
        ))));
        assert_eq!(deltas.len(), 1);
        assert!(matches!(deltas[0], LiveDelta::ApprovalsChanged { .. }));
        let snapshot = store.snapshot();
        assert!(snapshot.composer.can_interrupt);
        assert_eq!(snapshot.approvals.len(), 1);
        assert_eq!(snapshot.approvals[0].state, "APPROVAL_STATE_PENDING");
        assert!(store.approval("approval-1").is_some());
        assert_eq!(store.approval("approval-1").expect("approval").version, 2);
        assert!(store.remove_approval("approval-1"));
        assert!(!store.remove_approval("approval-1"));
        assert!(store.running());
    }

    #[test]
    fn preview_and_tool_updates_emit_deltas() {
        let mut store = opened();
        let attempt = crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt".into(),
        };
        let deltas = store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: attempt.clone(),
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "Hello".into(),
            replace: false,
            incomplete: false,
        }));
        assert!(matches!(deltas[0], LiveDelta::TextDelta { ref chunk, .. } if chunk == "Hello"));
        let deltas = store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: attempt.clone(),
            block_id: "r1".into(),
            kind: crate::conversation::BlockKind::Reasoning,
            text: "think".into(),
            replace: true,
            incomplete: true,
        }));
        assert!(matches!(deltas[0], LiveDelta::ReasoningDelta { .. }));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.preview.blocks.len(), 2);
        assert_eq!(snapshot.preview.blocks[1].kind, PreviewKind::Reasoning);
        assert!(snapshot.preview.incomplete);

        let activity = ToolActivity {
            id: ToolActivityId {
                call_id: "call".into(),
            },
            name: "read".into(),
            summary: None,
            order: 1,
            state: ToolState::Running,
            stages: vec![ToolStage::Execution],
            progress: Some("1/2".into()),
            failure_code: None,
            result: Vec::new(),
            outcome: ToolOutcome::Unspecified,
            attempt: Some(attempt),
            call_missing: false,
            questions: Vec::new(),
        };
        let deltas = store.apply_event(&conversation(ViewUpdate::ToolActivity(activity)));
        assert!(matches!(deltas[0], LiveDelta::ToolDelta { .. }));
        assert_eq!(store.snapshot().preview.tools.len(), 1);
    }

    #[test]
    fn committed_messages_reconcile_an_optimistic_bubble() {
        let mut store = opened();
        let client = store.begin_send("hello", 10, AppDeliveryChoice::Queue);
        let mut committed = message("m1", "hello", MessageRole::User, 11);
        committed.delivery_id = Some(client.clone());
        let deltas = store.apply_event(&conversation(ViewUpdate::Message {
            message: committed,
            origin: None,
            preview_prefix: None,
        }));
        assert!(deltas
            .iter()
            .any(|delta| matches!(delta, LiveDelta::MessageCommitted { .. })));
        let snapshot = store.snapshot();
        let item = snapshot.timeline.last().expect("item");
        assert_eq!(item.item_id, "m1");
        assert_eq!(item.state, ItemState::Committed);
        assert!(item.client_id.is_none());
    }

    #[test]
    fn history_replacement_and_older_pages_merge() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: crate::history::HistoryPage {
                    source: crate::history::HistorySource::Online,
                    projection: "p".into(),
                    complete: false,
                    messages: vec![message("m1", "one", MessageRole::User, 1)],
                    activities: Vec::new(),
                    continuation: None,
                },
                continuity: HistoryContinuity::Replacement,
            },
        )));
        assert_eq!(store.snapshot().timeline.len(), 1);
        assert_eq!(store.snapshot().status, LoadStatus::Ready);
        let token = store.begin_older_history();
        store.apply_older_page(
            token,
            &crate::history::HistoryPage {
                source: crate::history::HistorySource::Cache,
                projection: "p".into(),
                complete: true,
                messages: vec![message("m0", "zero", MessageRole::User, 0)],
                activities: Vec::new(),
                continuation: None,
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), 2);
        assert!(snapshot.history.complete);
        assert!(!snapshot.history.has_more);
        let token = store.begin_older_history();
        store.fail_older_history(token, AppError::from_code("timeout"));
        assert!(store.snapshot().history.error.is_some());
        assert_eq!(store.history_continuation(), None);
    }

    #[test]
    fn older_pages_stop_at_the_window_bound() {
        let mut store = opened();
        for page in 0..10 {
            let messages = (0..100)
                .map(|index| {
                    let at = i64::from(page * 100 + index);
                    message(&format!("p{page}-m{index}"), "body", MessageRole::User, at)
                })
                .collect();
            let token = store.begin_older_history();
            store.apply_older_page(token, &history_page(messages, Some(&format!("c{page}"))));
        }

        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
        assert!(!snapshot.history.window_capped);
        assert!(snapshot.history.can_load_older);

        let token = store.begin_older_history();
        store.apply_older_page(
            token,
            &history_page(
                vec![message("older", "body", MessageRole::User, -1)],
                Some("c10"),
            ),
        );

        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
        assert!(snapshot.history.window_capped);
        assert!(!snapshot.history.can_load_older);
        assert!(!snapshot.history.loading);
        // A refused page must not advance the continuation, or the next page
        // would splice in front of a head that is no longer in the window.
        assert_eq!(store.history_continuation().as_deref(), Some("c9"));
    }

    fn bug075_snapshot(
        messages: Vec<ConversationMessage>,
        continuation: Option<&str>,
    ) -> SessionEvent {
        event(SessionEventPayload::HistorySnapshot(HistorySnapshot {
            page: history_page(messages, continuation),
            continuity: HistoryContinuity::Replacement,
        }))
    }

    fn bug075_ids(store: &ConversationStore) -> Vec<String> {
        store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect()
    }

    #[test]
    fn bug075_stale_older_page_cannot_splice_after_replacement_or_cached_reload() {
        let p0: Vec<_> = (31..=60)
            .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
            .collect();
        let p1: Vec<_> = (61..=90)
            .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
            .collect();
        let old: Vec<_> = (1..=30)
            .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
            .collect();
        let expected_new: Vec<String> = (61..=90).map(|at| format!("m{at}")).collect();

        // Disjoint newer Replacement lands while an older page (requested at
        // continuation c30) is in flight.
        let mut store = opened();
        store.apply_event(&bug075_snapshot(p0.clone(), Some("c30")));
        assert_eq!(store.history_continuation().as_deref(), Some("c30"));
        let token = store.begin_older_history();
        store.apply_event(&bug075_snapshot(p1.clone(), Some("c60")));
        assert_eq!(bug075_ids(&store), expected_new);
        store.apply_older_page(token, &history_page(old.clone(), Some("c0")));
        assert_eq!(
            bug075_ids(&store),
            expected_new,
            "a late older page from the replaced window must be dropped instead of spliced across the gap"
        );
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("c60"),
            "the stale page must not overwrite the replacement continuation"
        );
        assert!(!store.snapshot().history.loading);

        // Explicit cached-history reload replaces the window and resets
        // continuation; a late older response for the previous window is stale.
        let mut store = opened();
        store.apply_event(&bug075_snapshot(p0.clone(), Some("c30")));
        let token = store.begin_older_history();
        store.apply_cached_history(&p1);
        assert_eq!(bug075_ids(&store), expected_new);
        store.apply_older_page(token, &history_page(old.clone(), Some("c0")));
        assert_eq!(
            bug075_ids(&store),
            expected_new,
            "cached reload must invalidate the in-flight older-page request"
        );
        assert_eq!(store.history_continuation(), None);
        assert!(!store.snapshot().history.loading);

        // Authoritative empty replacement clears the window; a late older page
        // must not resurrect rows from the old history.
        let mut store = opened();
        store.apply_event(&bug075_snapshot(p0, Some("c30")));
        let token = store.begin_older_history();
        let mut empty = history_page(Vec::new(), None);
        empty.complete = true;
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: empty,
                continuity: HistoryContinuity::Replacement,
            },
        )));
        assert!(bug075_ids(&store).is_empty());
        store.apply_older_page(token, &history_page(old, Some("c0")));
        assert!(
            bug075_ids(&store).is_empty(),
            "a stale older page must not resurrect rows after an authoritative empty replacement"
        );
        assert_eq!(store.history_continuation(), None);
        assert!(!store.snapshot().history.loading);
    }

    #[test]
    fn a_replacement_page_restores_paging() {
        let mut store = opened();
        store.history.window_capped = true;

        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: history_page(vec![message("m1", "one", MessageRole::User, 1)], Some("c1")),
                continuity: HistoryContinuity::Replacement,
            },
        )));

        let snapshot = store.snapshot();
        assert!(!snapshot.history.window_capped);
        assert!(snapshot.history.can_load_older);
    }

    #[test]
    fn live_commits_evict_the_oldest_inside_the_bound() {
        let mut store = opened();
        let messages = (0..WINDOW_MAX_ITEMS)
            .map(|index| {
                message(
                    &format!("m{index}"),
                    "body",
                    MessageRole::User,
                    i64::try_from(index).unwrap_or(0),
                )
            })
            .collect();
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: history_page(messages, Some("c0")),
                continuity: HistoryContinuity::Replacement,
            },
        )));
        assert_eq!(store.snapshot().timeline.len(), WINDOW_MAX_ITEMS);

        for index in 0..3 {
            store.apply_event(&conversation(ViewUpdate::Message {
                message: message(
                    &format!("live{index}"),
                    "reply",
                    MessageRole::Assistant,
                    i64::try_from(WINDOW_MAX_ITEMS + index).unwrap_or(0),
                ),
                origin: None,
                preview_prefix: None,
            }));
        }

        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
        assert_eq!(
            snapshot.timeline.first().map(|item| item.item_id.as_str()),
            Some("m3")
        );
        assert_eq!(
            snapshot.timeline.last().map(|item| item.item_id.as_str()),
            Some("live2")
        );
        assert!(snapshot.history.window_capped);
        assert!(!snapshot.history.can_load_older);
    }

    #[test]
    fn the_byte_budget_bounds_large_pages() {
        let mut store = opened();
        let body = "x".repeat(256 * 1024);
        let messages = (0..20)
            .map(|index| {
                message(
                    &format!("b{index}"),
                    &body,
                    MessageRole::Assistant,
                    i64::from(index),
                )
            })
            .collect();
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: history_page(messages, None),
                continuity: HistoryContinuity::Replacement,
            },
        )));

        let snapshot = store.snapshot();
        assert!(snapshot.timeline.len() < 20);
        assert_eq!(
            snapshot.timeline.last().map(|item| item.item_id.as_str()),
            Some("b19")
        );
        assert!(snapshot.history.window_capped);
    }

    #[test]
    fn a_single_oversized_message_is_kept() {
        let mut store = opened();
        let body = "x".repeat(WINDOW_MAX_TEXT_BYTES + 1);
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: history_page(
                    vec![message("huge", &body, MessageRole::Assistant, 1)],
                    None,
                ),
                continuity: HistoryContinuity::Replacement,
            },
        )));

        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), 1);
        assert_eq!(snapshot.timeline[0].item_id, "huge");
        assert!(snapshot.history.window_capped);
    }

    #[test]
    fn window_capped_only_appears_in_the_projection_when_set() {
        let mut store = opened();
        let value = serde_json::to_value(store.snapshot().history).expect("history json");
        assert!(value.get("window_capped").is_none());

        store.history.window_capped = true;
        let value = serde_json::to_value(store.snapshot().history).expect("history json");
        assert_eq!(value["window_capped"], serde_json::Value::Bool(true));
    }

    #[test]
    fn question_events_project_batches_and_details() {
        let mut store = opened();
        let view = QuestionView::current(
            QuestionStamp {
                observation_epoch: "e".into(),
                revision: 1,
            },
            vec![QuestionBatchInfo {
                session_id: "session".into(),
                batch_id: "batch".into(),
                source_epoch: "e".into(),
                version: 1,
                digest: vec![0; 32],
                phase: "QUESTION_OPEN".into(),
                questions: vec![QuestionItemInfo {
                    id: "q1".into(),
                    question: "Continue?".into(),
                    detail: Some("detail".into()),
                    header: Some("Header".into()),
                    options: vec![QuestionOptionInfo {
                        label: "Yes".into(),
                        description: Some("ok".into()),
                    }],
                    multi_select: true,
                    intent: None,
                }],
                answerable: true,
                content_unavailable: false,
            }],
        );
        let deltas = store.apply_event(&event(SessionEventPayload::Questions(view)));
        assert!(matches!(
            deltas[0],
            LiveDelta::QuestionsChanged { batches: 1, .. }
        ));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.questions.freshness, ViewFreshness::Current);
        let batch = &snapshot.questions.batches[0];
        assert_eq!(batch.batch_id, "batch");
        assert_eq!(batch.questions[0].header.as_deref(), Some("Header"));
        assert!(batch.questions[0].multi_select);
        assert!(store.question_batch("batch").is_some());
        assert!(store.question_batch("missing").is_none());
    }

    #[test]
    fn a_loading_question_baseline_does_not_erase_an_accepted_batch() {
        let mut store = opened();
        store.status = LoadStatus::Ready;
        let stamp = QuestionStamp {
            observation_epoch: "observation".into(),
            revision: 1,
        };
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::current(
                stamp,
                vec![QuestionBatchInfo {
                    session_id: "session".into(),
                    batch_id: "batch".into(),
                    source_epoch: "observation".into(),
                    version: 1,
                    digest: vec![0; 32],
                    phase: "QUESTION_OPEN".into(),
                    questions: vec![QuestionItemInfo {
                        id: "q1".into(),
                        question: "Continue?".into(),
                        detail: None,
                        header: None,
                        options: Vec::new(),
                        multi_select: false,
                        intent: None,
                    }],
                    answerable: true,
                    content_unavailable: false,
                }],
            ),
        )));
        assert_eq!(store.snapshot().questions.batches.len(), 1);
        assert!(matches!(
            store.activity_inputs(),
            Some(ActivityInputs {
                phase: SessionActivityPhase::AwaitingQuestion,
                ..
            })
        ));

        // A fresh observation attaches with a non-authoritative `loading`
        // baseline before its bounded question read returns. Only `Current`
        // may establish an empty pending collection, so the accepted batch
        // and its attention state must survive.
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::loading(),
        )));
        assert_eq!(
            store.snapshot().questions.batches.len(),
            1,
            "a non-authoritative question view must not erase an accepted batch"
        );
        assert!(matches!(
            store.activity_inputs(),
            Some(ActivityInputs {
                phase: SessionActivityPhase::AwaitingQuestion,
                ..
            })
        ));

        // An unavailable re-attach that carries no accepted state must not
        // wipe it either: the outage can outlast the re-attach attempt.
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::unavailable(None, Vec::new(), "host_offline"),
        )));
        assert_eq!(store.snapshot().questions.batches.len(), 1);

        // An Agent that does not support questions cannot answer them: the
        // stale batch must not remain actionable.
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::unsupported("unsupported"),
        )));
        assert!(store.snapshot().questions.batches.is_empty());
    }

    #[test]
    fn same_batch_id_with_a_changed_guard_gets_a_new_guard_token() {
        fn batch(version: u64, source_epoch: &str, digest_byte: u8) -> QuestionBatchInfo {
            QuestionBatchInfo {
                session_id: "session".into(),
                batch_id: "batch".into(),
                source_epoch: source_epoch.into(),
                version,
                digest: vec![digest_byte; 32],
                phase: "QUESTION_OPEN".into(),
                questions: vec![QuestionItemInfo {
                    id: "q1".into(),
                    question: "Continue?".into(),
                    detail: None,
                    header: None,
                    options: Vec::new(),
                    multi_select: false,
                    intent: None,
                }],
                answerable: true,
                content_unavailable: false,
            }
        }

        fn view(batch: QuestionBatchInfo) -> QuestionView {
            QuestionView::current(
                QuestionStamp {
                    observation_epoch: "observation".into(),
                    revision: 1,
                },
                vec![batch],
            )
        }

        fn token(store: &crate::app_state::stores::conversation::ConversationStore) -> String {
            let snapshot = store.snapshot();
            let batch = &snapshot.questions.batches[0];
            assert_eq!(batch.batch_id, "batch");
            assert!(!batch.guard_token.is_empty());
            batch.guard_token.clone()
        }

        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::Questions(view(batch(
            1, "epoch-a", 0,
        )))));
        let version_one = token(&store);

        store.apply_event(&event(SessionEventPayload::Questions(view(batch(
            2, "epoch-a", 0,
        )))));
        let version_two = token(&store);
        assert_ne!(
            version_two, version_one,
            "a batch version change under the same batch_id must invalidate edited UI state"
        );

        store.apply_event(&event(SessionEventPayload::Questions(view(batch(
            2, "epoch-b", 0,
        )))));
        let epoch_changed = token(&store);
        assert_ne!(
            epoch_changed, version_two,
            "a source epoch change under the same batch_id must invalidate edited UI state"
        );

        store.apply_event(&event(SessionEventPayload::Questions(view(batch(
            2, "epoch-b", 1,
        )))));
        let digest_changed = token(&store);
        assert_ne!(
            digest_changed, epoch_changed,
            "a digest change under the same batch_id must invalidate edited UI state"
        );

        store.apply_event(&event(SessionEventPayload::Questions(view(batch(
            2, "epoch-b", 1,
        )))));
        assert_eq!(
            token(&store),
            digest_changed,
            "an unchanged guard must keep the same token"
        );
    }

    #[test]
    fn unsupported_question_freshness_and_unavailable_history_are_projected() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::unsupported("unsupported_capability"),
        )));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.questions.freshness, ViewFreshness::Unsupported);
        assert!(snapshot.questions.error.is_some());
        let deltas = store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "timeout".into(),
        }));
        assert!(matches!(deltas[0], LiveDelta::Notice { .. }));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.history.error.expect("error").code,
            ErrorCode::Timeout
        );
        assert_eq!(snapshot.status, LoadStatus::Failed);
        assert_eq!(snapshot.availability, ConversationAvailability::Unavailable);
        assert!(!snapshot.composer.can_send);
        assert!(!snapshot.composer.can_select_model);
    }

    #[test]
    fn offline_history_keeps_a_cached_window_and_maps_availability() {
        let mut store = opened();
        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "host_offline".into(),
        }));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.status, LoadStatus::Ready);
        assert!(snapshot.history.cached);
        assert_eq!(snapshot.availability, ConversationAvailability::HostOffline);
        assert!(!snapshot.composer.can_send);

        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "conflict".into(),
        }));
        assert_eq!(
            store.snapshot().availability,
            ConversationAvailability::AgentOffline
        );
    }

    #[test]
    fn cached_history_snapshot_does_not_promote_connecting_to_live() {
        let mut store = opened();
        assert_eq!(
            store.snapshot().availability,
            ConversationAvailability::Live
        );

        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: HistoryPage {
                    source: HistorySource::Cache,
                    projection: "p1".into(),
                    complete: true,
                    messages: vec![message("cached-1", "local", MessageRole::Assistant, 1)],
                    activities: Vec::new(),
                    continuation: None,
                },
                continuity: HistoryContinuity::Replacement,
            },
        )));
        let cached = store.snapshot();
        assert_eq!(cached.status, LoadStatus::Ready);
        assert!(cached.history.cached);
        assert_eq!(cached.availability, ConversationAvailability::Live);
        assert!(cached.composer.can_send);

        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        let after_state = store.snapshot();
        assert_eq!(after_state.availability, ConversationAvailability::Live);
        assert!(
            after_state.history.cached,
            "a live event must not claim the visible cached window is online history"
        );

        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: HistoryPage {
                    source: HistorySource::Online,
                    projection: "p1".into(),
                    complete: true,
                    messages: vec![message("online-1", "live", MessageRole::Assistant, 2)],
                    activities: Vec::new(),
                    continuation: None,
                },
                continuity: HistoryContinuity::Replacement,
            },
        )));
        let live = store.snapshot();
        assert_eq!(live.status, LoadStatus::Ready);
        assert!(!live.history.cached);
        assert_eq!(live.availability, ConversationAvailability::Live);
        assert!(live.composer.can_send);
    }

    #[test]
    fn online_continuous_baseline_clears_cached_provenance() {
        let mut store = opened();
        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);
        assert!(store.snapshot().history.cached);

        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: HistoryPage {
                    source: HistorySource::Online,
                    projection: "p1".into(),
                    complete: true,
                    messages: vec![message("online-1", "live", MessageRole::Assistant, 2)],
                    activities: Vec::new(),
                    continuation: None,
                },
                // A cache-at-head open publishes its online baseline as a
                // continuous repair merge rather than a replacement.
                continuity: HistoryContinuity::Continuous,
            },
        )));

        let snapshot = store.snapshot();
        assert!(
            !snapshot.history.cached,
            "an accepted online baseline must end cached provenance"
        );
        assert!(snapshot.history.complete);
        assert!(snapshot.composer.can_send);
    }

    #[test]
    fn a_stale_state_event_does_not_revive_a_resolved_approval() {
        let mut store = opened();
        let approval = approval();
        store.apply_event(&conversation(ViewUpdate::State(state(
            false,
            vec![approval.clone()],
        ))));
        assert_eq!(store.snapshot().approvals.len(), 1);
        assert!(store.remove_approval("approval-1"));
        assert!(store.snapshot().approvals.is_empty());

        // A State snapshot queued before the approval command settled arrives
        // after the local success path removed the card.
        store.apply_event(&conversation(ViewUpdate::State(state(
            false,
            vec![approval],
        ))));
        assert!(
            store.snapshot().approvals.is_empty(),
            "an older State snapshot must not resurrect a resolved approval"
        );
    }

    #[test]
    fn an_unloaded_state_does_not_erase_a_known_pending_approval() {
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::State(state(
            true,
            vec![approval()],
        ))));
        assert_eq!(store.snapshot().approvals.len(), 1);

        // A fresh or resumed observation attaches with an empty approval cache
        // and a bounded ApprovalList read that is still in flight (or being
        // retried). Its baseline State is therefore not authoritative about the
        // pending set and must not silently clear the known approval prompt.
        let unloaded = SessionState {
            approvals_loaded: false,
            ..state(true, Vec::new())
        };
        let deltas = store.apply_event(&conversation(ViewUpdate::State(unloaded)));
        assert_eq!(
            store.snapshot().approvals.len(),
            1,
            "a retried approval read must not erase a known pending approval"
        );
        assert!(matches!(
            deltas
                .iter()
                .find(|delta| matches!(delta, LiveDelta::ApprovalsChanged { .. })),
            Some(LiveDelta::ApprovalsChanged { approvals, .. }) if approvals.len() == 1
        ));
    }

    #[test]
    fn bug074_reconnect_and_pause_preserve_known_approval_until_authoritative_state() {
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::State(state(
            true,
            vec![approval()],
        ))));
        assert_eq!(store.snapshot().approvals.len(), 1);

        // Reconnect: the store deliberately keeps known approvals, but the new
        // paged observation attaches with approvals_loaded=false first.
        let _ = store.begin_reconnect();
        let unloaded = SessionState {
            approvals_loaded: false,
            ..state(true, Vec::new())
        };
        let deltas = store.apply_event(&conversation(ViewUpdate::State(unloaded.clone())));
        assert_eq!(
            store.snapshot().approvals.len(),
            1,
            "reconnect baseline must not erase a known pending approval before the bounded read returns"
        );
        assert!(
            !deltas.iter().any(|delta| matches!(
                delta,
                LiveDelta::ApprovalsChanged { approvals, .. } if approvals.is_empty()
            )),
            "no empty ApprovalsChanged delta may be published for an unloaded baseline"
        );

        // Pause/foreground resume follows the same unloaded baseline path.
        store.pause();
        store.apply_event(&conversation(ViewUpdate::State(unloaded)));
        assert_eq!(
            store.snapshot().approvals.len(),
            1,
            "pause/resume baseline must not erase a known pending approval"
        );

        // A real authoritative empty list still clears a resolved approval.
        let deltas = store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
        assert!(store.snapshot().approvals.is_empty());
        assert!(matches!(
            deltas
                .iter()
                .find(|delta| matches!(delta, LiveDelta::ApprovalsChanged { .. })),
            Some(LiveDelta::ApprovalsChanged { approvals, .. }) if approvals.is_empty()
        ));
    }

    #[test]
    fn a_stale_questions_event_does_not_revive_an_answered_batch() {
        let mut store = opened();
        let view = QuestionView::current(
            QuestionStamp {
                observation_epoch: "e".into(),
                revision: 1,
            },
            vec![QuestionBatchInfo {
                session_id: "session".into(),
                batch_id: "batch".into(),
                source_epoch: "e".into(),
                version: 1,
                digest: vec![0; 32],
                phase: "QUESTION_OPEN".into(),
                questions: vec![QuestionItemInfo {
                    id: "q1".into(),
                    question: "Continue?".into(),
                    detail: None,
                    header: None,
                    options: Vec::new(),
                    multi_select: false,
                    intent: None,
                }],
                answerable: true,
                content_unavailable: false,
            }],
        );
        store.apply_event(&event(SessionEventPayload::Questions(view.clone())));
        assert_eq!(store.snapshot().questions.batches.len(), 1);
        assert!(store.remove_question("batch"));
        assert!(store.snapshot().questions.batches.is_empty());

        store.apply_event(&event(SessionEventPayload::Questions(view)));
        assert!(
            store.snapshot().questions.batches.is_empty(),
            "a question collection queued before settlement must not resurrect the batch"
        );
    }

    fn replacement_snapshot(
        source: HistorySource,
        complete: bool,
        messages: Vec<ConversationMessage>,
    ) -> SessionEvent {
        event(SessionEventPayload::HistorySnapshot(HistorySnapshot {
            page: HistoryPage {
                source,
                projection: "p".into(),
                complete,
                messages,
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        }))
    }

    #[test]
    fn online_complete_empty_replacement_clears_committed_rows_and_keeps_optimistic() {
        let mut store = opened();
        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);
        store.begin_send("pending", 2, AppDeliveryChoice::Send);

        store.apply_event(&replacement_snapshot(
            HistorySource::Online,
            true,
            Vec::new(),
        ));

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].state, ItemState::Pending);
        assert!(
            timeline.iter().all(|item| item.item_id != "cached-1"),
            "an authoritative online complete empty replacement clears committed rows"
        );
    }

    #[test]
    fn cache_empty_replacement_preserves_the_committed_window() {
        let mut store = opened();
        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);

        store.apply_event(&replacement_snapshot(
            HistorySource::Cache,
            true,
            Vec::new(),
        ));

        assert!(
            store
                .snapshot()
                .timeline
                .iter()
                .any(|item| item.item_id == "cached-1"),
            "a cache page must never wipe the visible transcript"
        );
    }

    #[test]
    fn incomplete_online_empty_replacement_preserves_the_committed_window() {
        let mut store = opened();
        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);

        store.apply_event(&replacement_snapshot(
            HistorySource::Online,
            false,
            Vec::new(),
        ));

        assert!(
            store
                .snapshot()
                .timeline
                .iter()
                .any(|item| item.item_id == "cached-1"),
            "an incomplete online page is not authoritative enough to clear the window"
        );
    }

    #[test]
    fn a_live_event_clears_a_failed_conversation_status() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "host_offline".into(),
        }));
        assert_eq!(store.snapshot().status, LoadStatus::Failed);

        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.availability, ConversationAvailability::Live);
        assert!(snapshot.error.is_none());
        assert_ne!(
            snapshot.status,
            LoadStatus::Failed,
            "a live event proves the watch is attached; a stale failed status must not survive"
        );
    }

    #[test]
    fn a_current_question_event_restores_live_availability() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "host_offline".into(),
        }));
        assert_eq!(
            store.snapshot().availability,
            ConversationAvailability::HostOffline
        );

        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::current(
                QuestionStamp {
                    observation_epoch: "e".into(),
                    revision: 2,
                },
                Vec::new(),
            ),
        )));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.availability, ConversationAvailability::Live);
        assert!(
            snapshot.error.is_none(),
            "a current question collection proves the observation is attached"
        );
    }

    #[test]
    fn an_initial_history_failure_survives_live_events_until_history_recovers() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "unavailable".into(),
        }));
        let failed = store.snapshot();
        assert_eq!(failed.status, LoadStatus::Failed);
        assert_eq!(failed.error.expect("error").code, ErrorCode::Unavailable);
        assert_eq!(
            failed.history.error.expect("history error").code,
            ErrorCode::Unavailable
        );
        assert_eq!(failed.availability, ConversationAvailability::AgentOffline);
        assert!(failed.timeline.is_empty());

        // Live connectivity proves the watch is attached, but it does not
        // supply the missing initial history baseline.
        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        store.apply_event(&event(SessionEventPayload::Questions(
            QuestionView::current(
                QuestionStamp {
                    observation_epoch: "e".into(),
                    revision: 2,
                },
                Vec::new(),
            ),
        )));
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-live", "live follow-up", MessageRole::Assistant, 20),
            origin: None,
            preview_prefix: None,
        }));
        let still_failed = store.snapshot();
        assert_eq!(
            still_failed.status,
            LoadStatus::Failed,
            "live traffic must not promote an unloaded history to ready"
        );
        assert_eq!(
            still_failed.error.expect("retained error").code,
            ErrorCode::Unavailable
        );
        assert_eq!(
            still_failed
                .history
                .error
                .expect("retained history error")
                .code,
            ErrorCode::Unavailable
        );
        assert_eq!(
            still_failed.availability,
            ConversationAvailability::AgentOffline,
            "history availability must stay distinct from live connectivity"
        );

        // A real history baseline recovers the conversation.
        store.apply_event(&event(SessionEventPayload::HistorySnapshot(
            HistorySnapshot {
                page: HistoryPage {
                    source: HistorySource::Online,
                    projection: "p1".into(),
                    complete: true,
                    messages: vec![message(
                        "m-history",
                        "recovered history",
                        MessageRole::Assistant,
                        10,
                    )],
                    activities: Vec::new(),
                    continuation: None,
                },
                continuity: HistoryContinuity::Replacement,
            },
        )));
        let recovered = store.snapshot();
        assert_eq!(recovered.status, LoadStatus::Ready);
        assert!(recovered.error.is_none());
        assert!(recovered.history.error.is_none());
        assert_eq!(recovered.availability, ConversationAvailability::Live);
        assert!(!recovered.history.cached);
        assert!(recovered
            .timeline
            .iter()
            .any(|item| item.item_id == "m-history"));
    }

    #[test]
    fn an_explicit_cached_history_reload_recovers_an_initial_history_failure() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "timeout".into(),
        }));
        assert_eq!(store.snapshot().status, LoadStatus::Failed);

        store.apply_cached_history(&[message(
            "cached-1",
            "local history",
            MessageRole::Assistant,
            1,
        )]);
        let recovered = store.snapshot();
        assert_eq!(recovered.status, LoadStatus::Ready);
        assert!(recovered.error.is_none());
        assert!(recovered.history.error.is_none());
        assert!(recovered.history.cached);
        assert!(recovered
            .timeline
            .iter()
            .any(|item| item.item_id == "cached-1"));
    }

    #[test]
    fn history_failure_retention_and_authority_mapping_hold_for_each_reason() {
        // HostOffline-group interruptions are recovered by a live event (the
        // watch is attached again). Every other initial baseline failure,
        // including authority closure, must survive live traffic so a revoked
        // session never looks like a recoverable empty conversation.
        for (code, availability, retains_failure) in [
            ("unavailable", ConversationAvailability::AgentOffline, true),
            ("timeout", ConversationAvailability::Unavailable, true),
            ("conflict", ConversationAvailability::AgentOffline, true),
            (
                "authority_closed",
                ConversationAvailability::SessionDeleted,
                true,
            ),
            (
                "session_deleted",
                ConversationAvailability::SessionDeleted,
                true,
            ),
            ("host_offline", ConversationAvailability::HostOffline, false),
            ("not_paired", ConversationAvailability::HostOffline, false),
            (
                "observation_interrupted",
                ConversationAvailability::HostOffline,
                false,
            ),
        ] {
            let mut store = opened();
            store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
                code: code.into(),
            }));
            let failed = store.snapshot();
            assert_eq!(failed.status, LoadStatus::Failed, "{code}");
            assert_eq!(
                failed.availability, availability,
                "{code} mapped to the wrong availability"
            );
            assert!(failed.history.error.is_some(), "{code}");

            store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
            let after_live = store.snapshot();
            if retains_failure {
                assert_eq!(
                    after_live.status,
                    LoadStatus::Failed,
                    "{code}: live traffic must not hide an unloaded history baseline"
                );
                assert!(
                    after_live.error.is_some() && after_live.history.error.is_some(),
                    "{code}: live traffic must not clear the history failure"
                );
                assert_eq!(
                    after_live.availability, availability,
                    "{code}: live traffic must not overwrite the authority availability"
                );
            } else {
                assert_ne!(
                    after_live.status,
                    LoadStatus::Failed,
                    "{code}: a live event recovers a transport interruption"
                );
                assert!(
                    after_live.error.is_none() && after_live.history.error.is_none(),
                    "{code}: a live event clears the transport interruption"
                );
                assert_eq!(
                    after_live.availability,
                    ConversationAvailability::Live,
                    "{code}"
                );
            }
        }
    }

    #[test]
    fn queue_projection_flattens_blocks_and_actions() {
        let mut store = opened();
        let token = store.begin_queue();
        assert_eq!(store.snapshot().queue_status, LoadStatus::Loading);
        store.apply_queue(
            token,
            &PendingQueue {
                session_id: "session".into(),
                available: true,
                running: true,
                items: vec![PendingQueueItem {
                    item_id: "item".into(),
                    placement: "QUEUE_PLACEMENT_BACK".into(),
                    delivery_id: Some("d".into()),
                    blocks: vec![
                        PendingQueueBlock::Text {
                            text: "hello".into(),
                        },
                        PendingQueueBlock::Attachment {
                            media_type: "image/png".into(),
                            name: "a.png".into(),
                            size: 3,
                            available: true,
                        },
                        PendingQueueBlock::Unavailable,
                    ],
                    actions: vec![
                        "QUEUE_ACTION_EDIT".into(),
                        "QUEUE_ACTION_REMOVE".into(),
                        "QUEUE_ACTION_PROMOTE".into(),
                        "OTHER".into(),
                    ],
                }],
            },
        );
        let snapshot = store.snapshot();
        assert!(store.queue_available());
        let queue = snapshot.queue.expect("queue");
        assert!(queue.running);
        assert_eq!(queue.items[0].text, "hello");
        assert_eq!(queue.items[0].attachments[0].name, "a.png");
        assert_eq!(queue.items[0].actions.len(), 3);
        assert_eq!(
            queue.items[0].actions,
            vec![
                QueueItemAction::Edit,
                QueueItemAction::Remove,
                QueueItemAction::Promote
            ]
        );
        let token = store.begin_queue();
        store.fail_queue(token, AppError::from_code("conflict"));
        assert!(store.snapshot().queue_error.is_some());
    }

    #[test]
    fn a_stale_queue_refresh_token_cannot_overwrite_the_newest_queue() {
        let mut store = opened();
        let stale = store.begin_queue();
        let newest = store.begin_queue();
        store.apply_queue(
            newest,
            &PendingQueue {
                session_id: "session".into(),
                available: true,
                running: false,
                items: vec![PendingQueueItem {
                    item_id: "new".into(),
                    placement: "QUEUE_PLACEMENT_BACK".into(),
                    delivery_id: None,
                    blocks: vec![PendingQueueBlock::Text { text: "new".into() }],
                    actions: Vec::new(),
                }],
            },
        );
        assert_eq!(
            store.snapshot().queue.as_ref().expect("queue").items[0].text,
            "new"
        );
        // The stale response and its failure both arrive last.
        store.apply_queue(
            stale,
            &PendingQueue {
                session_id: "session".into(),
                available: true,
                running: false,
                items: vec![PendingQueueItem {
                    item_id: "old".into(),
                    placement: "QUEUE_PLACEMENT_BACK".into(),
                    delivery_id: None,
                    blocks: vec![PendingQueueBlock::Text { text: "old".into() }],
                    actions: Vec::new(),
                }],
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.queue.expect("queue").items[0].text, "new");
        assert_eq!(snapshot.queue_status, LoadStatus::Ready);
        store.fail_queue(stale, AppError::from_code("timeout"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.queue_status, LoadStatus::Ready);
        assert!(snapshot.queue_error.is_none());
    }

    #[test]
    fn a_failed_send_rpc_after_a_live_commit_converges_and_keeps_the_deferred_interrupt() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        // The user taps stop before the send RPC answers: the interrupt defers.
        assert!(!store.request_interrupt());
        // The Host commits the user message live before the RPC errors out.
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-user", "hello", MessageRole::User, 11),
            origin: None,
            preview_prefix: None,
        }));
        assert!(
            store.converge_send_after_live_commit(&client_id),
            "a live-committed send converges"
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert!(!snapshot
            .timeline
            .iter()
            .any(|item| item.state == ItemState::Pending));
        assert!(
            store.claim_deferred_interrupt(),
            "the converged deferred interrupt is claimed"
        );
        assert!(
            !store.claim_deferred_interrupt(),
            "the deferred interrupt is claimed once"
        );
        assert!(store.snapshot().composer.interrupting);
        // The claim consumed the armed stop; another convergence leaves none.
        assert!(store.converge_send_after_live_commit(&client_id));
        assert!(!store.claim_deferred_interrupt());
    }

    #[test]
    fn a_claim_does_not_steal_a_deferred_stop_from_an_in_flight_send() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        // The user stops while the send is in flight: the stop is deferred and
        // no proof-driven claim may take it before the send is proven.
        assert!(!store.request_interrupt());
        assert!(
            !store.claim_deferred_interrupt(),
            "an in-flight send keeps the deferred stop unclaimed"
        );
        assert!(!store.snapshot().composer.interrupting);

        // The accepted receipt proves the send; the claim succeeds once.
        store.apply_send_receipt(
            &client_id,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-user".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.claim_deferred_interrupt());
        assert!(!store.claim_deferred_interrupt());
        assert!(store.snapshot().composer.interrupting);
        // A second user stop tap while the claimed RPC is in flight is ignored.
        assert!(!store.request_interrupt());
    }

    #[test]
    fn an_unconfirmed_send_rpc_failure_still_reports_the_failure() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        assert!(
            !store.converge_send_after_live_commit(&client_id),
            "without live proof the caller must report the original failure"
        );
    }

    #[test]
    fn send_receipts_and_failures_move_the_command_lifecycle() {
        let mut store = opened();
        let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
        let mut handle = CommandHandle {
            request_id: "r".into(),
            command_id: "c".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m1".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        };
        store.apply_send_receipt(&client, &handle);
        assert_eq!(store.command_status(), AppCommandStatus::Settled);
        assert_eq!(store.snapshot().timeline[0].item_id, "m1");

        let client = store.begin_send("again", 4, AppDeliveryChoice::Queue);
        store.fail_send(&client, &AppError::from_code("conflict"));
        assert_eq!(store.command_status(), AppCommandStatus::Rejected);
        assert_eq!(store.snapshot().timeline[1].state, ItemState::Failed);

        let client = store.begin_send("maybe", 5, AppDeliveryChoice::Queue);
        store.fail_send(&client, &AppError::from_code("unknown"));
        assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
        assert_eq!(store.snapshot().timeline[2].state, ItemState::Uncertain);

        store.begin_interrupt();
        handle.status = OnlineStatus::HostAccepted;
        store.apply_command_receipt(&handle);
        assert_eq!(store.command_status(), AppCommandStatus::Accepted);
        store.fail_command(&AppError::from_code("timeout"));
        assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
        store.fail_command(&AppError::from_code("conflict"));
        assert_eq!(store.command_status(), AppCommandStatus::Rejected);
    }

    fn command_handle(command_id: &str, status: OnlineStatus) -> CommandHandle {
        CommandHandle {
            command_id: command_id.into(),
            request_id: format!("req-{command_id}"),
            status,
            message_id: Some(format!("msg-{command_id}")),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }
    }

    #[test]
    fn bug076_auxiliary_receipt_cannot_replace_newer_send_banner() {
        let mut store = opened();
        // A queue/approval/question action starts while the banner is idle.
        let aux_token = store.begin_auxiliary_command();
        let aux_handle = command_handle("cmd-queue", OnlineStatus::Succeeded);
        // A newer send claims the composer banner before that receipt arrives.
        let client = store.begin_send("newer send", 10, AppDeliveryChoice::Send);
        assert_eq!(store.snapshot().command.status, AppCommandStatus::Submitted);
        assert!(
            !store.apply_auxiliary_receipt(aux_token, &aux_handle),
            "a stale auxiliary receipt must not overwrite a newer pending send banner"
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
        assert!(snapshot.command.command_id.is_none());
        assert_eq!(snapshot.command.delivery, Some(AppDeliveryChoice::Send));

        // The send settles; the late auxiliary receipt still must not replace
        // its settled identity/message/error banner.
        store.apply_send_receipt(
            &client,
            &command_handle("cmd-send", OnlineStatus::Succeeded),
        );
        let settled = store.snapshot().command;
        assert_eq!(settled.status, AppCommandStatus::Settled);
        assert_eq!(settled.command_id.as_deref(), Some("cmd-send"));
        assert!(!store.apply_auxiliary_receipt(aux_token, &aux_handle));
        let after = store.snapshot().command;
        assert_eq!(after.status, AppCommandStatus::Settled);
        assert_eq!(after.command_id.as_deref(), Some("cmd-send"));
        assert_eq!(after.message_id.as_deref(), Some("msg-cmd-send"));

        // A genuinely newer auxiliary action after the settled send can still
        // own and update the banner.
        let newer_aux = store.begin_auxiliary_command();
        assert!(store.apply_auxiliary_receipt(newer_aux, &aux_handle));
        let updated = store.snapshot().command;
        assert_eq!(updated.status, AppCommandStatus::Settled);
        assert_eq!(updated.command_id.as_deref(), Some("cmd-queue"));
    }

    #[test]
    fn bug076_auxiliary_failure_does_not_clear_inflight_interrupt_or_overwrite_newer_send() {
        let mut store = opened();
        store.begin_interrupt();
        assert!(store.snapshot().composer.interrupting);
        let aux_token = store.begin_auxiliary_command();
        // A question/queue failure lands while the stop RPC is still running.
        assert!(!store.fail_auxiliary_command(aux_token, &AppError::from_code("timeout"),));
        assert!(
            store.snapshot().composer.interrupting,
            "an unrelated auxiliary failure must not clear the in-flight stop guard"
        );
        assert_eq!(store.snapshot().command.status, AppCommandStatus::Submitted);

        // Only the interrupt's own failure clears interrupting and records the
        // failed interrupt outcome when the interrupt still owns the banner.
        store.fail_interrupt_command(&AppError::from_code("conflict"));
        assert!(!store.snapshot().composer.interrupting);
        assert_eq!(store.snapshot().command.status, AppCommandStatus::Rejected);
        assert_eq!(
            store
                .snapshot()
                .command
                .error
                .as_ref()
                .map(|error| error.code),
            Some(ErrorCode::Conflict)
        );

        // An older auxiliary failure after a newer send never overwrites the
        // send banner nor clears any stop state.
        let aux_token = store.begin_auxiliary_command();
        let _client = store.begin_send("newer", 20, AppDeliveryChoice::Send);
        assert!(!store.fail_auxiliary_command(aux_token, &AppError::from_code("timeout"),));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
        assert!(snapshot.command.error.is_none());
    }

    #[test]
    fn a_rejected_command_receipt_records_its_failure_code() {
        let mut store = opened();
        let mut handle = CommandHandle {
            request_id: "r".into(),
            command_id: "c".into(),
            status: OnlineStatus::Rejected,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        };
        store.apply_command_receipt(&handle);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
        assert_eq!(
            snapshot.command.error.as_ref().map(|error| error.code),
            Some(ErrorCode::HostRejected)
        );

        handle.status = OnlineStatus::HostOffline;
        store.apply_command_receipt(&handle);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
        assert_eq!(
            snapshot.command.error.as_ref().map(|error| error.code),
            Some(ErrorCode::HostOffline)
        );
    }

    #[test]
    fn a_late_failure_does_not_unsettle_a_confirmed_send() {
        let mut store = opened();
        let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
        let handle = CommandHandle {
            request_id: "r".into(),
            command_id: "c".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m1".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        };
        store.apply_send_receipt(&client, &handle);
        assert_eq!(store.command_status(), AppCommandStatus::Settled);

        store.fail_send(&client, &AppError::from_code("timeout"));
        assert_eq!(store.command_status(), AppCommandStatus::Settled);
        assert_eq!(store.snapshot().timeline[0].state, ItemState::Committed);
    }

    #[test]
    fn a_late_acceptance_does_not_overwrite_a_settled_command() {
        let mut store = opened();
        let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
        store.apply_send_receipt(
            &newer,
            &CommandHandle {
                request_id: "req-new".into(),
                command_id: "cmd-new".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-new".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert_eq!(store.command_status(), AppCommandStatus::Settled);

        // An older concurrent send can report HostAccepted after the newer
        // one has already settled. That receipt belongs to the older bubble
        // and must not replace the settled command banner.
        store.apply_send_receipt(
            &older,
            &CommandHandle {
                request_id: "req-old".into(),
                command_id: "cmd-old".into(),
                status: OnlineStatus::HostAccepted,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(snapshot.command.command_id.as_deref(), Some("cmd-new"));
        assert_eq!(snapshot.command.message_id.as_deref(), Some("m-new"));
    }

    fn settled_newer_turn() -> (ConversationStore, String) {
        let mut store = opened();
        let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
        store.apply_send_receipt(
            &newer,
            &CommandHandle {
                request_id: "req-new".into(),
                command_id: "cmd-new".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-new".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.snapshot().running);
        (store, older)
    }

    #[test]
    fn a_late_failure_does_not_end_a_newer_settled_turn() {
        let (mut store, older) = settled_newer_turn();
        store.fail_send(&older, &AppError::from_code("conflict"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert!(
            snapshot.running,
            "a failure for an older send must not clear the newer settled turn"
        );
    }

    #[test]
    fn a_late_rejection_does_not_end_a_newer_settled_turn() {
        let (mut store, older) = settled_newer_turn();
        store.apply_send_receipt(
            &older,
            &CommandHandle {
                request_id: "req-old".into(),
                command_id: "cmd-old".into(),
                status: OnlineStatus::Rejected,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert!(
            snapshot.running,
            "a rejection for an older send must not clear the newer settled turn"
        );
    }

    #[test]
    fn an_older_failure_still_clears_after_a_queued_send_settles() {
        let mut store = opened();
        let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        let newer = store.begin_send("second", 4, AppDeliveryChoice::Queue);
        store.apply_send_receipt(
            &newer,
            &CommandHandle {
                request_id: "req-new".into(),
                command_id: "cmd-new".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-new".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.snapshot().running);

        store.fail_send(&older, &AppError::from_code("conflict"));
        assert!(
            !store.snapshot().running,
            "a queued newer send must not keep a failed running send active"
        );
    }

    #[test]
    fn a_queued_send_does_not_disable_the_settled_turn_guard() {
        let (mut store, older) = settled_newer_turn();
        let _queued = store.begin_send("third", 5, AppDeliveryChoice::Queue);
        assert!(store.snapshot().running);

        store.fail_send(&older, &AppError::from_code("conflict"));
        assert!(
            store.snapshot().running,
            "a queued send must not let an older failure clear the settled turn"
        );
    }

    #[test]
    fn an_attempt_end_clears_the_active_turn_guard() {
        let mut store = opened();
        let first = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        store.apply_send_receipt(
            &first,
            &CommandHandle {
                request_id: "req-first".into(),
                command_id: "cmd-first".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-first".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.snapshot().running);
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "attempt-first".into(),
            },
            outcome: crate::conversation::AttemptOutcome::Committed,
        }));
        assert!(!store.snapshot().running);

        let next = store.begin_send("next", 4, AppDeliveryChoice::Steer);
        store.fail_send(&next, &AppError::from_code("conflict"));
        assert!(
            !store.snapshot().running,
            "an ended turn must not protect a later failed send"
        );
    }

    #[test]
    fn a_late_receipt_for_an_older_send_cannot_restart_a_newer_ended_turn() {
        let mut store = opened();
        let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
        store.apply_send_receipt(
            &newer,
            &CommandHandle {
                request_id: "req-new".into(),
                command_id: "cmd-new".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-new".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "attempt-new".into(),
            },
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "new output".into(),
            replace: false,
            incomplete: false,
        }));
        assert!(store.snapshot().running);

        // A delayed end for an older attempt belongs to that attempt, not to
        // the newer turn that is streaming now.
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "attempt-old".into(),
            },
            outcome: crate::conversation::AttemptOutcome::Committed,
        }));
        assert!(
            store.snapshot().running,
            "a stale attempt end must not stop the newer turn"
        );

        // The newer turn then ends for real.
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "attempt-new".into(),
            },
            outcome: crate::conversation::AttemptOutcome::Committed,
        }));
        assert!(!store.snapshot().running, "the newer turn ended");

        // Delayed control receipts for the older concurrent send arrive after
        // the newer turn ended. They may update only that older submission;
        // they must not restart the session or move the command banner back.
        for status in [OnlineStatus::HostAccepted, OnlineStatus::Succeeded] {
            store.apply_send_receipt(
                &older,
                &CommandHandle {
                    request_id: "req-old".into(),
                    command_id: "cmd-old".into(),
                    status,
                    message_id: (status == OnlineStatus::Succeeded).then(|| "m-old".into()),
                    delivery_id: None,
                    model_selection: None,
                    lifecycle_receipt: None,
                    question_receipt: None,
                },
            );
            let snapshot = store.snapshot();
            assert!(
                !snapshot.running,
                "a late {status:?} for an older send must not restart the newer ended turn"
            );
            assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
            assert_eq!(snapshot.command.command_id.as_deref(), Some("cmd-new"));
            assert_eq!(snapshot.command.message_id.as_deref(), Some("m-new"));
        }
    }

    #[test]
    fn an_older_send_outcome_cannot_replace_a_newer_pending_command_banner() {
        let mut store = opened();
        let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
        let _newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);

        // The newer submission owns the banner while it is still pending.
        store.fail_send(&older, &AppError::from_code("conflict"));
        let snapshot = store.snapshot();
        assert_eq!(
            snapshot.command.status,
            AppCommandStatus::Submitted,
            "an older send's failure must not replace the newer submission's banner"
        );
        assert!(snapshot.command.error.is_none());
        assert_eq!(
            snapshot.timeline[0].state,
            ItemState::Failed,
            "the older submission still owns its own row"
        );

        // A late settlement for that older submission cannot take the banner
        // from the newer pending submission either.
        store.apply_send_receipt(
            &older,
            &CommandHandle {
                request_id: "req-old".into(),
                command_id: "cmd-old".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-old".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
        assert!(snapshot.command.command_id.is_none());
        assert!(snapshot.command.message_id.is_none());
        assert!(snapshot.running);
    }

    #[test]
    fn an_earlier_send_failure_still_marks_its_bubble_failed_after_a_newer_send_settles() {
        let mut store = opened();
        let first = store.begin_send("first", 3, AppDeliveryChoice::Queue);
        let second = store.begin_send("second", 4, AppDeliveryChoice::Queue);
        let handle = CommandHandle {
            request_id: "r2".into(),
            command_id: "c2".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m2".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        };
        store.apply_send_receipt(&second, &handle);
        assert_eq!(store.command_status(), AppCommandStatus::Settled);

        // The earlier send fails after the newer send settled: its optimistic
        // bubble must become Failed without unsettling the newer command view.
        store.fail_send(&first, &AppError::from_code("conflict"));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(snapshot.timeline[0].item_id, "m2");
        assert_eq!(snapshot.timeline[0].state, ItemState::Committed);
        assert_eq!(snapshot.timeline[1].item_id, first);
        assert_eq!(snapshot.timeline[1].state, ItemState::Failed);
    }

    #[test]
    fn finish_wait_does_not_overwrite_a_terminal_phase_with_cancelled() {
        let mut store = opened();
        store.begin_wait(Some("w1".into()));
        store.finish_wait(WaitPhase::Quiescent);
        let revision = store.revision();
        store.finish_wait(WaitPhase::Cancelled);
        assert_eq!(store.snapshot().wait.phase, WaitPhase::Quiescent);
        assert_eq!(store.revision(), revision);
    }

    #[test]
    fn retrying_failed_text_reuses_the_bubble_as_pending() {
        let mut store = opened();
        let failed = store.begin_send("again", 4, AppDeliveryChoice::Queue);
        store.fail_send(&failed, &AppError::from_code("conflict"));
        assert_eq!(store.snapshot().timeline[0].state, ItemState::Failed);

        let retried = store.begin_send("again", 6, AppDeliveryChoice::Queue);
        let snapshot = store.snapshot();
        assert_eq!(retried, failed);
        assert_eq!(snapshot.timeline.len(), 1);
        assert_eq!(snapshot.timeline[0].state, ItemState::Pending);
        assert_eq!(snapshot.timeline[0].authored_at_unix_ms, 6);
        assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
    }

    #[test]
    fn a_second_identical_send_while_pending_stays_a_separate_bubble() {
        let mut store = opened();
        let first = store.begin_send("same", 4, AppDeliveryChoice::Queue);
        let second = store.begin_send("same", 5, AppDeliveryChoice::Queue);
        assert_ne!(first, second);
        let snapshot = store.snapshot();
        assert_eq!(snapshot.timeline.len(), 2);
        assert_eq!(
            snapshot.timeline[0].client_id.as_deref(),
            Some(first.as_str())
        );
        assert_eq!(
            snapshot.timeline[1].client_id.as_deref(),
            Some(second.as_str())
        );
        assert!(snapshot
            .timeline
            .iter()
            .all(|item| item.state == ItemState::Pending));
    }

    #[test]
    fn a_receipt_does_not_duplicate_a_message_already_loaded_from_history() {
        let mut store = opened();
        let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
        store.apply_history_snapshot(&HistorySnapshot {
            page: crate::history::HistoryPage {
                source: crate::history::HistorySource::Online,
                projection: "p".into(),
                complete: false,
                messages: vec![message("m1", "hello", MessageRole::User, 4)],
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        });
        // The page and the optimistic bubble describe the same submission.
        assert_eq!(store.snapshot().timeline.len(), 2);

        store.apply_send_receipt(
            &client,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m1".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].item_id, "m1");
        assert_eq!(timeline[0].state, ItemState::Committed);
        assert_eq!(timeline[0].authored_at_unix_ms, 4);
    }

    #[test]
    fn a_recovered_receipt_for_an_unknown_operation_does_not_settle_a_pending_send() {
        let mut store = opened();
        let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
        store.set_send_operation_id(&first, "op-first".into());
        let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
        store.set_send_operation_id(&second, "op-second".into());

        store.apply_recovered_receipt(
            "op-stale",
            &CommandHandle {
                command_id: "cmd-stale".into(),
                request_id: "op-stale".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-stale".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 2);
        assert!(timeline.iter().all(|item| item.state == ItemState::Pending));
        assert!(timeline
            .iter()
            .all(|item| item.client_id.as_deref() != Some("m-stale")));
    }

    #[test]
    fn a_recovered_receipt_with_a_conflicting_operation_id_does_not_settle_a_sole_send() {
        let mut store = opened();
        let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
        store.set_send_operation_id(&first, "op-first".into());

        store.apply_recovered_receipt(
            "op-stale",
            &CommandHandle {
                command_id: "cmd-stale".into(),
                request_id: "req-stale".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-stale".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 1);
        assert_eq!(timeline[0].client_id.as_deref(), Some(first.as_str()));
        assert_eq!(timeline[0].state, ItemState::Pending);
        assert_ne!(timeline[0].item_id, "m-stale");
    }

    #[test]
    fn a_recovered_receipt_matches_its_exact_operation_even_when_request_id_differs() {
        let mut store = opened();
        let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
        store.set_send_operation_id(&first, "op-first".into());
        let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
        store.set_send_operation_id(&second, "op-second".into());

        store.apply_recovered_receipt(
            "op-first",
            &CommandHandle {
                command_id: "cmd-first".into(),
                request_id: "host-req-99".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-first".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0].item_id, "m-first");
        assert_eq!(timeline[0].state, ItemState::Committed);
        assert_eq!(timeline[1].client_id.as_deref(), Some(second.as_str()));
        assert_eq!(timeline[1].state, ItemState::Pending);
    }

    #[test]
    fn an_identityless_receipt_does_not_choose_between_two_failed_bubbles() {
        let mut store = opened();
        let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
        let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
        store.fail_send(&first, &AppError::from_code("conflict"));
        store.fail_send(&second, &AppError::from_code("conflict"));

        store.apply_recovered_receipt(
            "",
            &CommandHandle {
                command_id: "cmd-unknown".into(),
                request_id: String::new(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-unknown".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 2);
        assert!(timeline.iter().all(|item| item.state == ItemState::Failed));
        assert!(timeline
            .iter()
            .all(|item| item.item_id != "m-unknown" && item.client_id.is_some()));
    }

    #[test]
    fn delivery_validation_tracks_capabilities() {
        let mut store = opened();
        assert!(store.set_delivery(AppDeliveryChoice::Queue));
        assert!(!store.set_delivery(AppDeliveryChoice::Send));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.delivery.selected, Some(AppDeliveryChoice::Queue));
        assert_eq!(snapshot.delivery.choices.len(), 2);
    }

    #[test]
    fn delivery_projects_the_effective_running_and_idle_modes() {
        let mut store = ConversationStore::default();
        assert_eq!(
            store.snapshot().delivery.running,
            Some(AppDeliveryChoice::Queue),
            "no source advertised yet: the native queue is the last resort"
        );
        store.open(&session());
        store.apply_capabilities(
            Some(SessionCapabilities {
                delivery_modes: vec![
                    "START_IF_IDLE".into(),
                    "ENQUEUE_AFTER_RUN".into(),
                    "STEER".into(),
                ],
                interrupt: true,
                ..SessionCapabilities::default()
            }),
            false,
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.delivery.running, Some(AppDeliveryChoice::Queue));
        assert_eq!(snapshot.delivery.idle, Some(AppDeliveryChoice::Send));

        assert!(store.set_default_running_delivery(AppDeliveryChoice::Steer));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.delivery.running, Some(AppDeliveryChoice::Steer));
        assert_eq!(snapshot.delivery.idle, Some(AppDeliveryChoice::Send));
        assert_eq!(
            snapshot.delivery.selected,
            Some(AppDeliveryChoice::Queue),
            "the instance preference is not the user's explicit composer choice"
        );
    }

    #[test]
    fn default_running_delivery_survives_open_close_pause_and_reconnect() {
        let mut store = opened();
        assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Queue);
        assert!(store.set_default_running_delivery(AppDeliveryChoice::Steer));
        let revision = store.revision();
        assert!(
            !store.set_default_running_delivery(AppDeliveryChoice::Steer),
            "re-recording the same preference must not bump the revision"
        );
        assert_eq!(store.revision(), revision);

        store.close();
        assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
        store.open(&session());
        store.apply_capabilities(
            Some(SessionCapabilities {
                delivery_modes: vec!["ENQUEUE_AFTER_RUN".into(), "STEER".into()],
                interrupt: true,
                ..SessionCapabilities::default()
            }),
            true,
        );
        assert_eq!(
            store.snapshot().delivery.running,
            Some(AppDeliveryChoice::Steer)
        );
        store.pause();
        assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
        store.begin_reconnect();
        assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
        assert_eq!(
            store.snapshot().delivery.running,
            Some(AppDeliveryChoice::Steer)
        );
        store.apply_capabilities(None, false);
        assert_eq!(
            store.snapshot().delivery.running,
            Some(AppDeliveryChoice::Queue),
            "a source that does not advertise steer falls back to its own default"
        );
        assert_eq!(
            store.default_running_delivery(),
            AppDeliveryChoice::Steer,
            "the unsupported preference is retained, not rewritten"
        );
    }

    #[test]
    fn failures_and_watch_end_are_visible() {
        let mut store = opened();
        store.watch_ended();
        let snapshot = store.snapshot();
        assert!(snapshot.watch.ended);
        assert!(!snapshot.watch.live);
        // A bare stream end carries no error, so it is a transient watch loss:
        // it stays recoverable and keeps the non-terminal offline projection.
        assert_eq!(snapshot.availability, ConversationAvailability::HostOffline);
        assert!(store.needs_auto_reconnect("host"));
        assert!(store.needs_resume_reconnect("host"));
        assert!(matches!(
            store.connection_presentation(),
            crate::app_state::snapshot::SessionConnectionPresentation::HostOffline { .. }
        ));
        assert!(!snapshot.running);
        store.open_failed(AppError::from_code("host_offline"));
        assert_eq!(store.snapshot().status, LoadStatus::Failed);
        assert!(store.snapshot().error.is_some());
        store.mark_ready();
        assert_eq!(store.snapshot().status, LoadStatus::Ready);
    }

    #[test]
    fn auto_reconnect_skips_live_and_terminal_states() {
        let mut store = opened();
        assert!(!store.needs_auto_reconnect("host"));
        assert!(!store.needs_auto_reconnect("other-host"));

        // A Host/Agent outage is recoverable once the connection or catalog
        // says the source is back.
        store.open_failed(AppError::from_code("host_offline"));
        assert!(store.needs_auto_reconnect("host"));
        assert!(!store.needs_auto_reconnect("other-host"));

        // Authority, scope and missing-object failures are authoritative and
        // must not be retried just because the Host connection recovered.
        for terminal in [
            "revoked",
            "unauthorized",
            "authentication_required",
            "authorization_expired",
            "not_found",
            "protocol_version_incompatible",
            "unsupported_capability",
        ] {
            let mut store = opened();
            store.open_failed(AppError::from_code(terminal));
            assert!(
                !store.needs_auto_reconnect("host"),
                "{terminal} must not auto-reconnect"
            );
        }
    }

    #[test]
    fn events_for_another_session_are_ignored_by_the_store() {
        let mut store = opened();
        let other = SessionEvent {
            session: crate::api::SessionKey {
                host_id: "host".into(),
                session_id: "other".into(),
            },
            observation_id: "obs".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload: SessionEventPayload::HistoryUnavailable {
                code: "host_offline".into(),
            },
        };
        let deltas = store.apply_event(&other);
        assert!(deltas.is_empty());
        assert!(store.snapshot().history.error.is_none());
        assert!(store.snapshot().error.is_none());
        assert_eq!(store.snapshot().status, LoadStatus::Loading);
    }

    #[test]
    fn attempt_end_and_reset_clear_preview_state() {
        let mut store = opened();
        let attempt = crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt".into(),
        };
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: attempt.clone(),
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "partial".into(),
            replace: false,
            incomplete: false,
        }));
        let deltas = store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt.clone(),
            outcome: crate::conversation::AttemptOutcome::Interrupted,
        }));
        assert!(matches!(
            deltas[0],
            LiveDelta::AttemptEnded {
                committed: false,
                ..
            }
        ));
        let deltas = store.apply_event(&conversation(ViewUpdate::Reset));
        assert!(matches!(deltas[0], LiveDelta::Notice { .. }));
        assert!(store.snapshot().preview.is_empty());
    }

    #[test]
    fn stale_attempt_end_does_not_clear_a_newer_preview() {
        let mut store = opened();
        let old = crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-old".into(),
        };
        let current = crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-new".into(),
        };
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: current,
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "new output".into(),
            replace: false,
            incomplete: false,
        }));
        assert!(store.snapshot().running);

        // Previews are best-effort while control updates are reliable, so an
        // end for an older attempt can arrive after a newer attempt starts.
        let deltas = store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: old,
            outcome: crate::conversation::AttemptOutcome::Interrupted,
        }));

        assert!(
            deltas.is_empty(),
            "a stale attempt end must not be projected to the shell"
        );
        let snapshot = store.snapshot();
        assert!(snapshot.running);
        assert_eq!(snapshot.preview.attempt_id.as_deref(), Some("attempt-new"));
        assert_eq!(snapshot.preview.blocks.len(), 1);
        assert!(!snapshot.preview.incomplete);
    }

    #[test]
    fn queue_action_labels_map_to_core_actions() {
        assert_eq!(
            core_queue_action(QueueItemAction::Edit),
            PendingQueueAction::Edit
        );
        assert_eq!(
            core_queue_action(QueueItemAction::Remove),
            PendingQueueAction::Remove
        );
        assert_eq!(
            core_queue_action(QueueItemAction::Promote),
            PendingQueueAction::Promote
        );
        assert!(queue_action("QUEUE_ACTION_EDIT").is_some());
        assert!(queue_action("nonsense").is_none());
    }

    #[test]
    fn already_committed_message_does_not_steal_second_optimistic_send_with_same_text() {
        let mut store = opened();
        let first = store.begin_send("yes", 10, AppDeliveryChoice::Send);
        store.apply_send_receipt(
            &first,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m1".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let second = store.begin_send("yes", 20, AppDeliveryChoice::Send);

        // Live event for the first already-committed message arrives while the
        // second send of identical text is still pending.
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m1", "yes", MessageRole::User, 11),
            origin: None,
            preview_prefix: None,
        }));

        let timeline = store.snapshot().timeline;
        assert_eq!(timeline.len(), 2);
        assert_eq!(timeline[0].item_id, "m1");
        assert_eq!(timeline[0].state, ItemState::Committed);
        assert_eq!(timeline[1].item_id, second);
        assert_eq!(timeline[1].state, ItemState::Pending);
    }

    #[test]
    fn rejected_send_receipt_marks_optimistic_item_failed() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        store.apply_send_receipt(
            &client_id,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Rejected,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );

        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
        assert_eq!(snapshot.timeline.len(), 1);
        assert_eq!(snapshot.timeline[0].state, ItemState::Failed);
    }

    #[test]
    fn open_resets_wait_and_close_clears_delivery_and_queue_error() {
        let mut store = opened();
        store.begin_wait(Some("w1".into()));
        store.finish_wait(WaitPhase::TimedOut);
        store.open(&SessionRef::new("host", "session-2"));
        assert_eq!(store.snapshot().wait.phase, WaitPhase::Idle);

        store.apply_capabilities(
            Some(SessionCapabilities {
                delivery_modes: vec!["ENQUEUE_AFTER_RUN".into()],
                ..SessionCapabilities::default()
            }),
            true,
        );
        assert!(store.set_delivery(AppDeliveryChoice::Queue));
        let token = store.begin_queue();
        store.fail_queue(token, AppError::from_code("host_offline"));
        store.close();
        let snapshot = store.snapshot();
        assert!(store.selected_delivery.is_none());
        assert!(snapshot.queue_error.is_none());
    }

    #[test]
    fn tool_delta_carries_attempt_id_and_recovered_receipt_reconciles_optimistic_item() {
        let mut store = opened();
        let attempt = crate::conversation::AttemptRef {
            live_epoch: "epoch-1".into(),
            attempt_id: "attempt-1".into(),
        };
        let activity = crate::conversation::ToolActivity {
            id: crate::conversation::ToolActivityId {
                call_id: "call-1".into(),
            },
            name: "shell".into(),
            summary: Some("ls".into()),
            order: 1,
            state: crate::conversation::ToolState::Running,
            stages: vec![crate::conversation::ToolStage::Execution],
            progress: None,
            failure_code: None,
            result: Vec::new(),
            outcome: crate::conversation::ToolOutcome::Unspecified,
            attempt: Some(attempt),
            call_missing: false,
            questions: Vec::new(),
        };
        let deltas = store.apply_event(&conversation(ViewUpdate::ToolActivity(activity)));
        assert!(matches!(
            &deltas[0],
            LiveDelta::ToolDelta {
                attempt_id: Some(id),
                call_id,
                ..
            } if id == "attempt-1" && call_id == "call-1"
        ));

        let client_id = store.begin_send("retry me", 10, AppDeliveryChoice::Send);
        store.set_send_operation_id(&client_id, "op-123".into());
        store.fail_send(&client_id, &AppError::from_code("timed_out"));
        assert_eq!(
            store.snapshot().command.request_id.as_deref(),
            Some("op-123")
        );
        assert_eq!(store.snapshot().timeline[0].state, ItemState::Failed);
        assert_eq!(
            store.snapshot().timeline[0].operation_id.as_deref(),
            Some("op-123")
        );

        store.apply_recovered_receipt(
            "op-123",
            &CommandHandle {
                command_id: "cmd-recovered".into(),
                request_id: "req-recovered".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-recovered".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let snapshot = store.snapshot();
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(snapshot.timeline.len(), 1);
        assert_eq!(snapshot.timeline[0].item_id, "m-recovered");
        assert_eq!(snapshot.timeline[0].state, ItemState::Committed);
    }

    #[test]
    fn active_preview_and_running_queue_enable_interrupt() {
        let mut store = opened();
        let attempt = crate::conversation::AttemptRef {
            live_epoch: "epoch-1".into(),
            attempt_id: "attempt-1".into(),
        };
        assert!(!store.snapshot().composer.can_interrupt);
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt,
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Reasoning,
            text: "thinking".into(),
            replace: false,
            incomplete: false,
        }));
        assert!(store.snapshot().running);
        assert!(store.snapshot().composer.can_interrupt);

        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        assert!(!store.snapshot().running);
        assert!(!store.snapshot().composer.can_interrupt);

        let token = store.begin_queue();
        store.apply_queue(
            token,
            &PendingQueue {
                session_id: "session".into(),
                available: true,
                running: true,
                items: Vec::new(),
            },
        );
        assert!(store.snapshot().running);
        assert!(store.snapshot().composer.can_interrupt);
    }

    #[test]
    fn accepted_send_starts_running_and_assistant_commit_finishes_it() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        assert!(
            !store.snapshot().working,
            "unaccepted optimistic send must not project Agent working before delivery"
        );
        store.apply_send_receipt(
            &client_id,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-user".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.snapshot().running);
        assert!(store.snapshot().working);
        assert!(store.snapshot().composer.can_interrupt);

        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-assistant", "hi there", MessageRole::Assistant, 20),
            origin: None,
            preview_prefix: None,
        }));
        // Assistant message commit alone (e.g. a tool-call step) keeps running
        // active; authoritative State(Idle) or AttemptEnded clears running.
        assert!(store.snapshot().running);
        assert!(store.snapshot().working);
        store.apply_event(&conversation(ViewUpdate::State(
            crate::conversation::SessionState {
                session: None,
                live_epoch: "epoch".into(),
                revision: 2,
                history_head: "h2".into(),
                projection_id: "p1".into(),
                run_phase: crate::conversation::RunPhase::Idle,
                approvals: vec![],
                approvals_loaded: true,
            },
        )));
        assert!(!store.snapshot().running);
        assert!(!store.snapshot().working);
        assert!(!store.snapshot().composer.can_interrupt);
    }

    #[test]
    fn working_only_state_transitions_bump_the_conversation_revision() {
        // An optimistic send projects running but not working. When the Host
        // confirms the turn, working flips without running changing; clients
        // that re-render on snapshot revisions must still observe it.
        let mut store = opened();
        let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        assert!(store.snapshot().running);
        assert!(!store.snapshot().working);
        let before = store.revision();
        store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
        assert!(store.snapshot().running);
        assert!(store.snapshot().working);
        assert!(
            store.revision() > before,
            "confirmed running must publish a working snapshot"
        );

        // A Host idle report while an optimistic send is still pending keeps
        // running true (the optimistic send owns it) but clears working.
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
        assert!(store.snapshot().working);
        let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        assert!(store.snapshot().working);
        assert!(store.snapshot().running);
        let before = store.revision();
        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        assert!(store.snapshot().running);
        assert!(!store.snapshot().working);
        assert!(
            store.revision() > before,
            "authoritative idle must publish working=false"
        );
    }

    #[test]
    fn interrupt_during_in_flight_send_defers_until_receipt_and_clears_running() {
        let mut store = opened();
        let client_id = store.begin_send("cancel me", 10, AppDeliveryChoice::Send);
        assert!(store.snapshot().running);
        assert!(store.snapshot().composer.can_interrupt);

        assert!(!store.request_interrupt());
        assert!(!store.snapshot().running);
        assert!(!store.snapshot().composer.can_interrupt);

        store.apply_send_receipt(
            &client_id,
            &CommandHandle {
                command_id: "cmd-1".into(),
                request_id: "req-1".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("m-user".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(store.deferred_interrupt_ready());
        assert!(!store.snapshot().running);
        assert!(store.claim_deferred_interrupt());
    }

    #[test]
    fn unavailable_or_failed_conversation_clears_running_state() {
        let mut store = opened();
        let _ = store.begin_send("hi", 10, AppDeliveryChoice::Send);
        assert!(store.snapshot().running);

        store.mark_unavailable(
            ConversationAvailability::Unavailable,
            AppError::from_code("internal"),
        );
        let snapshot = store.snapshot();
        assert!(!snapshot.running);
        assert!(!snapshot.composer.can_interrupt);
    }

    #[test]
    fn failed_reconnect_clears_reconnecting_flag_and_preserves_history_error_code() {
        let mut store = ConversationStore::default();
        store.open(&SessionRef::new("host", "session"));
        let _ = store.begin_reconnect();
        assert!(store.snapshot().watch.reconnecting);

        store.mark_unavailable(
            ConversationAvailability::AgentOffline,
            AppError::new(ErrorCode::Unavailable),
        );
        let unavailable = store.snapshot();
        assert!(
            !unavailable.watch.reconnecting,
            "mark_unavailable must clear watch.reconnecting after a failed reconnect"
        );
        assert_eq!(
            unavailable.history.error.as_ref().map(|err| err.code),
            Some(ErrorCode::Unavailable),
            "mark_unavailable must preserve the caller error code on history.error"
        );

        let _ = store.begin_reconnect();
        assert!(store.snapshot().watch.reconnecting);
        store.open_failed(AppError::new(ErrorCode::Timeout));
        assert!(
            !store.snapshot().watch.reconnecting,
            "open_failed must clear watch.reconnecting after a failed reconnect"
        );
    }

    #[test]
    fn reconciling_uncertain_send_via_live_message_clears_in_flight_send() {
        let mut store = opened();
        let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        store.fail_send(&client_id, &AppError::new(ErrorCode::Timeout));
        // Server commits the user message and emits it live; reconcile_optimistic matches it.
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-user", "hello", MessageRole::User, 11),
            origin: None,
            preview_prefix: None,
        }));
        // Server finishes turn and reports Idle.
        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        assert!(
            !store.snapshot().running,
            "State(Idle) after reconciled uncertain send must clear running"
        );
        assert!(
            store.request_interrupt(),
            "orphaned in_flight_sends must not defer future interrupts"
        );
    }

    #[test]
    fn apply_send_receipt_resorts_promoted_message_ahead_of_pending_bubbles() {
        let mut store = opened();
        let first = store.begin_send("first", 10, AppDeliveryChoice::Send);
        let second = store.begin_send("second", 20, AppDeliveryChoice::Send);
        let handle = CommandHandle {
            command_id: "cmd-2".into(),
            request_id: "req-2".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-second".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        };
        store.apply_send_receipt(&second, &handle);
        let snapshot = store.snapshot();
        let ids: Vec<(&str, ItemState)> = snapshot
            .timeline
            .iter()
            .map(|item| (item.item_id.as_str(), item.state))
            .collect();
        assert_eq!(
            ids,
            vec![
                ("m-second", ItemState::Committed),
                (first.as_str(), ItemState::Pending),
            ],
            "committed items must precede pending optimistic bubbles"
        );
    }

    #[test]
    fn an_optimistic_promotion_and_authoritative_echo_keep_chronological_order() {
        let mut store = opened();
        store.apply_history_snapshot(&HistorySnapshot {
            page: history_page(
                vec![message("a1", "earlier", MessageRole::Assistant, 1_000)],
                Some("older"),
            ),
            continuity: HistoryContinuity::Replacement,
        });
        // The device clock trails the Host clock: the local send time is 900
        // while the Host authored the previous row at 1_000.
        let client = store.begin_send("hello", 900, AppDeliveryChoice::Send);
        store.apply_send_receipt(
            &client,
            &CommandHandle {
                command_id: "cmd".into(),
                request_id: "req".into(),
                status: OnlineStatus::Succeeded,
                message_id: Some("u1".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let ids = |store: &ConversationStore| {
            store
                .snapshot()
                .timeline
                .iter()
                .map(|item| item.item_id.clone())
                .collect::<Vec<_>>()
        };
        assert_eq!(
            ids(&store),
            ["a1", "u1"],
            "a just-accepted message must not jump ahead of earlier committed rows"
        );
        // A committed row can land between the local promotion and the
        // authoritative echo of the user's own message.
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("a2", "in between", MessageRole::Assistant, 1_002),
            origin: None,
            preview_prefix: None,
        }));
        // The authoritative echo carries the Host timestamp and must restore
        // the chronological position, not stay where the optimistic row sat.
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("u1", "hello", MessageRole::User, 1_005),
            origin: None,
            preview_prefix: None,
        }));
        assert_eq!(
            ids(&store),
            ["a1", "a2", "u1"],
            "the authoritative echo must place the committed message in order"
        );
    }

    #[test]
    fn observation_interrupted_maps_to_host_offline_and_recovers_on_live_events() {
        let mut store = opened();
        let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        store.apply_event(&SessionEvent {
            session: SessionRef::new("host", "session").key(),
            observation_id: "obs".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload: SessionEventPayload::HistoryUnavailable {
                code: "observation_interrupted".into(),
            },
        });
        let interrupted = store.snapshot();
        assert_eq!(
            interrupted.availability,
            ConversationAvailability::HostOffline
        );
        assert_eq!(
            interrupted.error.expect("error").code,
            ErrorCode::HostOffline
        );
        assert!(!interrupted.running);
        assert!(interrupted.preview.is_empty());

        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-reply", "recovered", MessageRole::Assistant, 20),
            origin: None,
            preview_prefix: None,
        }));
        let recovered = store.snapshot();
        assert_eq!(recovered.availability, ConversationAvailability::Live);
        assert!(recovered.error.is_none());
        assert!(!recovered.history.cached);
    }

    #[test]
    fn pause_and_reconnect_preserve_timeline_and_draft_and_clear_preview() {
        let mut store = opened();
        store.set_draft(Some("unsent draft".into()));
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m1", "hello", MessageRole::User, 10),
            origin: None,
            preview_prefix: None,
        }));
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "att-1".into(),
            },
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "streaming...".into(),
            replace: false,
            incomplete: false,
        }));
        store.pause();
        let paused = store.snapshot();
        assert_eq!(paused.availability, ConversationAvailability::Reconnecting);
        assert_eq!(paused.timeline.len(), 1);
        assert_eq!(paused.draft.as_deref(), Some("unsent draft"));
        assert!(paused.preview.is_empty());
        assert!(paused.composer.can_reconnect);

        let reconnected = store.begin_reconnect();
        assert!(reconnected.is_some());
        assert_eq!(store.snapshot().timeline.len(), 1);
        assert_eq!(store.snapshot().draft.as_deref(), Some("unsent draft"));
    }

    #[test]
    fn user_message_commit_never_clears_assistant_live_preview() {
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "att-1".into(),
            },
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "assistant typing".into(),
            replace: false,
            incomplete: false,
        }));
        let deltas = store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-user", "follow-up", MessageRole::User, 15),
            origin: None,
            preview_prefix: None,
        }));
        assert!(
            !deltas
                .iter()
                .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })),
            "user message commit must never clear assistant live preview"
        );
        assert_eq!(store.snapshot().preview.blocks.len(), 1);
    }

    #[test]
    fn session_deleted_disables_reconnect_and_offline_disables_load_older() {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: "session_deleted".into(),
        }));
        let deleted = store.snapshot();
        assert_eq!(
            deleted.availability,
            ConversationAvailability::SessionDeleted
        );
        assert!(!deleted.composer.can_reconnect);
        assert!(!deleted.history.can_load_older);
    }

    #[test]
    fn queued_send_while_running_skips_optimistic_bubble_and_interrupt_guards_double_tap() {
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::State(
            crate::conversation::SessionState {
                session: None,
                live_epoch: "epoch".into(),
                revision: 1,
                history_head: "h1".into(),
                projection_id: "p1".into(),
                run_phase: crate::conversation::RunPhase::Running,
                approvals: vec![],
                approvals_loaded: true,
            },
        )));
        let _ = store.begin_send("queued item", 10, AppDeliveryChoice::Queue);
        assert!(
            store.snapshot().timeline.is_empty(),
            "queued send while running must not insert an optimistic bubble"
        );
        assert!(store.request_interrupt());
        assert!(store.snapshot().composer.interrupting);
        assert!(!store.snapshot().composer.can_interrupt);
        assert!(!store.request_interrupt());
    }

    #[test]
    fn active_tool_label_and_question_can_cancel_projection() {
        let mut store = opened();
        store.apply_event(&conversation(ViewUpdate::ToolActivity(
            crate::conversation::ToolActivity {
                id: crate::conversation::ToolActivityId {
                    call_id: "c1".into(),
                },
                name: "bash".into(),
                summary: Some("cargo test".into()),
                order: 1,
                state: crate::conversation::ToolState::Running,
                stages: vec![crate::conversation::ToolStage::Execution],
                progress: None,
                failure_code: None,
                result: Vec::new(),
                outcome: crate::conversation::ToolOutcome::Unspecified,
                attempt: Some(crate::conversation::AttemptRef {
                    live_epoch: "epoch".into(),
                    attempt_id: "att-1".into(),
                }),
                call_missing: false,
                questions: Vec::new(),
            },
        )));
        assert_eq!(
            store.snapshot().preview.active_tool_label.as_deref(),
            Some("cargo test")
        );

        let open_batch = crate::api::QuestionBatchInfo {
            session_id: "s1".into(),
            batch_id: "b-open".into(),
            source_epoch: "e1".into(),
            version: 1,
            digest: vec![1; 32],
            phase: "QUESTION_OPEN".into(),
            answerable: true,
            content_unavailable: false,
            questions: vec![],
        };
        let continued_batch = crate::api::QuestionBatchInfo {
            batch_id: "b-cont".into(),
            phase: "QUESTION_CONTINUED".into(),
            ..open_batch.clone()
        };
        store.seed_questions(crate::api::QuestionView::current(
            crate::api::QuestionStamp {
                observation_epoch: "e1".into(),
                revision: 1,
            },
            vec![open_batch, continued_batch],
        ));
        let batches = store.snapshot().questions.batches;
        assert!(batches[0].can_cancel);
        assert!(!batches[1].can_cancel);

        assert!(store.remove_question("b-open"));
        assert!(!store.remove_question("b-open"));
        assert_eq!(store.snapshot().questions.batches.len(), 1);
        assert_eq!(store.snapshot().questions.batches[0].batch_id, "b-cont");
    }

    #[test]
    fn idle_state_clears_stale_preview_and_emits_preview_cleared() {
        let mut store = ConversationStore::default();
        let session = SessionRef {
            host_id: "h1".into(),
            session_id: "s1".into(),
        };
        store.open(&session);
        let _ = store.apply_view_update(
            &session,
            &ViewUpdate::Preview {
                attempt: crate::conversation::AttemptRef {
                    live_epoch: "epoch".into(),
                    attempt_id: "att-1".into(),
                },
                block_id: "b1".into(),
                kind: crate::conversation::BlockKind::Text,
                text: "partial".into(),
                replace: false,
                incomplete: true,
            },
        );
        assert!(store.snapshot().preview.incomplete);

        let deltas = store.apply_view_update(
            &session,
            &ViewUpdate::State(crate::conversation::SessionState {
                run_phase: RunPhase::Idle,
                ..Default::default()
            }),
        );
        assert!(!store.snapshot().running);
        assert_eq!(store.snapshot().preview, LivePreview::default());
        assert!(deltas
            .iter()
            .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));
    }

    #[test]
    fn committed_attempt_end_waits_for_authoritative_idle_when_host_running() {
        let mut store = opened();
        let session = store.session.clone().unwrap();
        let _ = store.apply_view_update(
            &session,
            &ViewUpdate::State(crate::conversation::SessionState {
                run_phase: RunPhase::Running,
                ..Default::default()
            }),
        );
        let attempt = crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "step-1".into(),
        };
        let _ = store.apply_view_update(
            &session,
            &ViewUpdate::Preview {
                attempt: attempt.clone(),
                block_id: "b1".into(),
                kind: crate::conversation::BlockKind::Text,
                text: "Checking...".into(),
                replace: false,
                incomplete: false,
            },
        );
        let deltas = store.apply_view_update(
            &session,
            &ViewUpdate::AttemptEnded {
                attempt,
                outcome: crate::conversation::AttemptOutcome::Committed,
            },
        );
        assert!(
            store.snapshot().running,
            "a committed step must not flicker running off while Host State is Running"
        );
        assert!(store.snapshot().preview.is_empty());
        assert!(deltas
            .iter()
            .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));

        // Authoritative turn/end pushes State(Idle) and immediately ends running.
        let _ = store.apply_view_update(
            &session,
            &ViewUpdate::State(crate::conversation::SessionState {
                run_phase: RunPhase::Idle,
                ..Default::default()
            }),
        );
        assert!(!store.snapshot().running);
    }

    #[test]
    fn committed_tool_call_owns_its_id_and_blocks_preview_reinsertion() {
        use crate::conversation::{
            content_block, AttemptRef, ContentBlock, ToolActivity, ToolActivityId, ToolOutcome,
            ToolState,
        };

        let make_tool = |call_id: &str,
                         summary: Option<&str>,
                         state: ToolState,
                         attempt: Option<AttemptRef>| ToolActivity {
            id: ToolActivityId {
                call_id: call_id.into(),
            },
            name: "bash".into(),
            summary: summary.map(str::to_owned),
            order: 1,
            state,
            stages: Vec::new(),
            progress: None,
            failure_code: None,
            result: Vec::new(),
            outcome: ToolOutcome::Unspecified,
            attempt,
            call_missing: false,
            questions: Vec::new(),
        };

        let mut store = opened();
        let session = store.session().expect("session").clone();
        let attempt = AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "a-tool".into(),
        };

        let deltas = store.apply_view_update(
            &session,
            &ViewUpdate::ToolActivity(make_tool(
                "c1",
                Some("Tool completed"),
                ToolState::Running,
                Some(attempt.clone()),
            )),
        );
        assert!(matches!(
            &deltas[0],
            LiveDelta::ToolDelta { summary: None, call_id, .. } if call_id == "c1"
        ));
        assert_eq!(store.snapshot().preview.tools.len(), 1);

        let committed_tool = ConversationMessage {
            message_id: "tool-1".into(),
            role: MessageRole::Tool,
            blocks: vec![ContentBlock {
                block_id: "b1".into(),
                content: Some(content_block::Content::ToolActivity(make_tool(
                    "c1",
                    Some("ls -la"),
                    ToolState::Succeeded,
                    None,
                ))),
            }],
            authored_at_unix_ms: 100,
            delivery_id: None,
        };
        let deltas = store.apply_view_update(
            &session,
            &ViewUpdate::Message {
                message: committed_tool,
                origin: None,
                preview_prefix: None,
            },
        );
        assert!(!deltas
            .iter()
            .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));
        assert!(store.snapshot().preview.tools.is_empty());

        // Late ToolActivity for the committed call_id must not re-insert or emit ToolDelta.
        let late = store.apply_view_update(
            &session,
            &ViewUpdate::ToolActivity(make_tool(
                "c1",
                Some("late"),
                ToolState::Running,
                Some(attempt),
            )),
        );
        assert!(late.is_empty());
        assert!(store.snapshot().preview.tools.is_empty());
    }

    #[test]
    fn overlapping_replacement_after_a_live_message_keeps_the_live_tail() {
        let mut store = opened();
        let session = store.session().expect("session").clone();
        let mut initial_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("older-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });

        // The live tail commits after the Host captured the next page but before
        // that page is applied.
        store.apply_view_update(
            &session,
            &ViewUpdate::Message {
                message: message("a2", "step-2", MessageRole::Assistant, 30),
                origin: None,
                preview_prefix: None,
            },
        );

        // A delayed overlapping tail page cannot prove `a2` stale.
        let mut tail_page = history_page(
            vec![message("a1", "step-1", MessageRole::Assistant, 20)],
            Some("tail-cursor"),
        );
        tail_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: tail_page,
            continuity: HistoryContinuity::Replacement,
        });

        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(
            ids,
            ["u1", "a1", "a2"],
            "an overlapping page must not wipe a message that committed after it was captured"
        );
    }

    #[test]
    fn an_identical_overlapping_page_adopts_a_refreshed_continuation() {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("old-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });

        // The reconnect page covers the exact same rows with a re-issued
        // cursor (fresh fixed cut). The window's oldest row is unchanged, so
        // the page's cursor describes the same next position and wins.
        let mut same_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("fresh-cursor"),
        );
        same_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: same_page,
            continuity: HistoryContinuity::Replacement,
        });

        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["u1", "a1"]);
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("fresh-cursor"),
            "an identical page's refreshed continuation must replace the old cut"
        );
    }

    #[test]
    fn an_overlapping_complete_page_with_a_loaded_prefix_clears_paging_but_keeps_loaded_rows() {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("p0", "earlier", MessageRole::User, 5),
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("prefix-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });

        // The Host now certifies the window is complete. Loaded prefix rows stay
        // visible (a replacement never evicts already-loaded rows), but the dead
        // continuation and has_more must go.
        let mut complete_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            None,
        );
        complete_page.projection = "proj-1".into();
        complete_page.complete = true;
        store.apply_history_snapshot(&HistorySnapshot {
            page: complete_page,
            continuity: HistoryContinuity::Replacement,
        });

        let snapshot = store.snapshot();
        let ids: Vec<String> = snapshot
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["p0", "u1", "a1"]);
        assert!(snapshot.history.complete);
        assert!(!snapshot.history.has_more);
        assert_eq!(store.history_continuation(), None);
    }

    #[test]
    fn an_overlapping_complete_replacement_clears_stale_paging_state() {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("older-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("older-cursor")
        );

        // A reconnect delivers the same window but now complete: the Host has
        // no older rows, so the previous continuation is dead. The replacement
        // page is authoritative for paging state even though it overlaps the
        // loaded rows and the timeline merge keeps them.
        let mut complete_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            None,
        );
        complete_page.projection = "proj-1".into();
        complete_page.complete = true;
        store.apply_history_snapshot(&HistorySnapshot {
            page: complete_page,
            continuity: HistoryContinuity::Replacement,
        });

        let snapshot = store.snapshot();
        assert!(
            snapshot.history.complete,
            "the page says the window is complete"
        );
        assert!(
            !snapshot.history.has_more,
            "a complete replacement page must clear the stale continuation"
        );
        assert!(
            !snapshot.history.can_load_older,
            "no load-older affordance may survive a complete page"
        );
        assert_eq!(store.history_continuation(), None);
    }

    #[test]
    fn an_overlapping_replacement_that_adds_older_rows_adopts_the_page_continuation() {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("old-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });

        // The reconnect page extends further back than the loaded window, so
        // its continuation points before the new oldest row. Keeping the old
        // cursor would request a page that overlaps messages already loaded.
        let mut wider_page = history_page(
            vec![
                message("p0", "earlier", MessageRole::User, 5),
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("new-cursor"),
        );
        wider_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: wider_page,
            continuity: HistoryContinuity::Replacement,
        });

        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["p0", "u1", "a1"]);
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("new-cursor"),
            "the merged window now starts at the page's oldest row, so its cursor wins"
        );
    }

    #[test]
    fn an_overlapping_replacement_extending_behind_the_loaded_prefix_adopts_the_page_continuation()
    {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("a1", "step-1", MessageRole::Assistant, 20),
                message("b1", "step-2", MessageRole::Assistant, 30),
                message("c1", "step-3", MessageRole::Assistant, 40),
            ],
            Some("prefix-cursor"),
        );
        initial_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        });

        // The reconnect page overlaps the loaded tail but reaches behind the
        // loaded prefix. The merged window's oldest row is now the page's
        // oldest, so the page's continuation is the only one that can advance
        // load-older without requesting rows already in the window.
        let mut wider_page = history_page(
            vec![
                message("p0", "earlier", MessageRole::User, 5),
                message("b1", "step-2", MessageRole::Assistant, 30),
                message("c1", "step-3", MessageRole::Assistant, 40),
            ],
            Some("page-cursor"),
        );
        wider_page.projection = "proj-1".into();
        store.apply_history_snapshot(&HistorySnapshot {
            page: wider_page,
            continuity: HistoryContinuity::Replacement,
        });

        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["p0", "a1", "b1", "c1"]);
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("page-cursor"),
            "a page that reaches behind the loaded prefix supersedes its cursor"
        );
    }

    #[test]
    fn overlapping_replacement_page_preserves_loaded_prefix_and_continuation() {
        let mut store = opened();
        let mut initial_page = history_page(
            vec![
                message("u1", "question", MessageRole::User, 10),
                message("a1", "step-1", MessageRole::Assistant, 20),
            ],
            Some("older-cursor"),
        );
        initial_page.projection = "proj-1".into();
        let initial = HistorySnapshot {
            page: initial_page,
            continuity: HistoryContinuity::Replacement,
        };
        store.apply_history_snapshot(&initial);
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("older-cursor")
        );

        // A mid-turn reconnect delivers a fresh tail page that overlaps `a1`
        // and adds `a2`, with a newer continuation pointing after `u1`.
        let mut tail_page = history_page(
            vec![
                message("a1", "step-1", MessageRole::Assistant, 20),
                message("a2", "step-2", MessageRole::Assistant, 30),
            ],
            Some("tail-cursor"),
        );
        tail_page.projection = "proj-1".into();
        let reconnect_tail = HistorySnapshot {
            page: tail_page,
            continuity: HistoryContinuity::Replacement,
        };
        store.apply_history_snapshot(&reconnect_tail);

        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["u1", "a1", "a2"]);
        assert_eq!(
            store.history_continuation().as_deref(),
            Some("older-cursor"),
            "merging at the tail must keep the earlier paging cursor"
        );

        // A new projection id must still perform a full replacement.
        let mut next_proj = history_page(
            vec![message("a2", "step-2", MessageRole::Assistant, 30)],
            None,
        );
        next_proj.projection = "proj-2".into();
        let new_projection = HistorySnapshot {
            page: next_proj,
            continuity: HistoryContinuity::Replacement,
        };
        store.apply_history_snapshot(&new_projection);
        let ids: Vec<String> = store
            .snapshot()
            .timeline
            .into_iter()
            .map(|item| item.item_id)
            .collect();
        assert_eq!(ids, ["a2"]);
        assert_eq!(store.history_continuation(), None);
    }

    // -- activity derivation -------------------------------------------------

    fn question_view(answerable: bool, content_unavailable: bool) -> QuestionView {
        QuestionView::current(
            QuestionStamp {
                observation_epoch: "epoch".into(),
                revision: 1,
            },
            vec![QuestionBatchInfo {
                session_id: "session".into(),
                batch_id: "batch".into(),
                source_epoch: "epoch".into(),
                version: 1,
                digest: vec![1; 32],
                phase: "QUESTION_OPEN".into(),
                questions: vec![QuestionItemInfo {
                    id: "q1".into(),
                    question: "Continue?".into(),
                    detail: None,
                    header: None,
                    options: vec![QuestionOptionInfo {
                        label: "Yes".into(),
                        description: None,
                    }],
                    multi_select: false,
                    intent: None,
                }],
                answerable,
                content_unavailable,
            }],
        )
    }

    fn attempt(id: &str) -> crate::conversation::AttemptRef {
        crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: id.into(),
        }
    }

    fn running_state() -> crate::conversation::SessionState {
        crate::conversation::SessionState {
            session: None,
            live_epoch: "epoch".into(),
            revision: 1,
            history_head: "h1".into(),
            projection_id: "p1".into(),
            run_phase: RunPhase::Running,
            approvals: Vec::new(),
            approvals_loaded: true,
        }
    }

    fn idle_state() -> crate::conversation::SessionState {
        crate::conversation::SessionState {
            run_phase: RunPhase::Idle,
            ..running_state()
        }
    }

    #[test]
    fn activity_inputs_follow_the_fixed_priority_order() {
        let mut store = opened();
        store.mark_ready();
        // A ready session that never ran a turn is historically idle.
        assert_eq!(store.activity_inputs(), None);

        // 1. Actionable approvals win over everything else.
        store.apply_capabilities(None, true);
        store.seed_approvals(vec![approval_info(&approval())]);
        store.seed_questions(question_view(true, false));
        let inputs = store.activity_inputs().expect("approval input");
        assert_eq!(inputs.phase, SessionActivityPhase::AwaitingApproval);
        assert_eq!(inputs.pending_count, 1);

        // A resolved approval stops counting.
        store.replace_approvals(Vec::new());
        let inputs = store.activity_inputs().expect("question input");
        assert_eq!(inputs.phase, SessionActivityPhase::AwaitingQuestion);
        assert_eq!(inputs.pending_count, 1);

        // An unanswerable or unavailable batch does not count.
        store.seed_questions(question_view(false, false));
        let inputs = store.activity_inputs().expect("running input");
        assert_eq!(inputs.phase, SessionActivityPhase::Running);
        assert_eq!(inputs.pending_count, 0);
        store.seed_questions(question_view(true, true));
        assert_eq!(
            store.activity_inputs().expect("running input").phase,
            SessionActivityPhase::Running
        );
        store.replace_questions(question_view(true, false));

        // 2. Without attention input a running turn wins.
        store.replace_questions(QuestionView::current(
            QuestionStamp {
                observation_epoch: "epoch".into(),
                revision: 2,
            },
            Vec::new(),
        ));
        store.apply_capabilities(None, true);
        assert_eq!(
            store.activity_inputs().expect("running").phase,
            SessionActivityPhase::Running
        );

        // 3. Then the terminal phase of the last turn.
        store.apply_capabilities(None, false);
        store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        let inputs = store.activity_inputs().expect("failed");
        assert_eq!(inputs.phase, SessionActivityPhase::Failed);
        assert_eq!(inputs.pending_count, 0);
        store.seed_last_turn_phase(Some(SessionActivityPhase::Completed));
        assert_eq!(
            store.activity_inputs().expect("completed").phase,
            SessionActivityPhase::Completed
        );
        store.seed_last_turn_phase(Some(SessionActivityPhase::Running));
        assert_eq!(
            store.activity_inputs(),
            None,
            "only terminal last-turn phases project activity"
        );
    }

    #[test]
    fn activity_inputs_require_an_open_ready_conversation() {
        let mut store = ConversationStore::default();
        assert_eq!(store.activity_inputs(), None);
        store.open(&session());
        store.apply_capabilities(None, true);
        assert_eq!(
            store.activity_inputs(),
            None,
            "a loading conversation has no activity until it is ready"
        );
        store.mark_ready();
        assert_eq!(
            store.activity_inputs().expect("ready running").phase,
            SessionActivityPhase::Running
        );
        store.close();
        assert_eq!(store.activity_inputs(), None);
    }

    #[test]
    fn terminal_turn_tracking_follows_attempt_outcomes() {
        // An attempt that ends outside an authoritative Host turn classifies
        // the turn immediately.
        let mut store = opened();
        store.mark_ready();
        let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
        assert_eq!(
            store.activity_inputs().expect("running").phase,
            SessionActivityPhase::Running
        );
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt("a1"),
            outcome: AttemptOutcome::Interrupted,
        }));
        assert_eq!(
            store.activity_inputs().expect("failed").phase,
            SessionActivityPhase::Failed
        );

        for outcome in [
            AttemptOutcome::Committed,
            AttemptOutcome::Abandoned,
            AttemptOutcome::AttemptFailed,
        ] {
            let mut store = opened();
            store.mark_ready();
            let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
            store.apply_event(&conversation(ViewUpdate::AttemptEnded {
                attempt: attempt("a1"),
                outcome,
            }));
            let expected = if outcome == AttemptOutcome::Committed {
                SessionActivityPhase::Completed
            } else {
                SessionActivityPhase::Failed
            };
            assert_eq!(
                store.activity_inputs().expect("terminal").phase,
                expected,
                "outcome {outcome:?}"
            );
        }

        // An unspecified outcome leaves the phase unchanged.
        let mut store = opened();
        store.mark_ready();
        let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt("a1"),
            outcome: AttemptOutcome::Unspecified,
        }));
        assert_eq!(store.activity_inputs(), None);
    }

    #[test]
    fn an_authoritative_host_turn_completes_only_when_it_ends() {
        let mut store = opened();
        store.mark_ready();
        store.apply_event(&conversation(ViewUpdate::State(running_state())));
        // A committed step inside an authoritative Host turn is not the end.
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt("a1"),
            outcome: AttemptOutcome::Committed,
        }));
        assert_eq!(
            store.activity_inputs().expect("running").phase,
            SessionActivityPhase::Running
        );
        store.apply_event(&conversation(ViewUpdate::State(idle_state())));
        assert_eq!(
            store.activity_inputs().expect("completed").phase,
            SessionActivityPhase::Completed
        );

        // An explicit failure is never overwritten by the turn-end boundary.
        let mut store = opened();
        store.mark_ready();
        store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        store.apply_event(&conversation(ViewUpdate::State(running_state())));
        store.apply_event(&conversation(ViewUpdate::State(idle_state())));
        assert_eq!(
            store.activity_inputs().expect("failed").phase,
            SessionActivityPhase::Failed
        );

        // A non-authoritative idle State writes no terminal phase.
        let mut store = opened();
        store.mark_ready();
        store.apply_event(&conversation(ViewUpdate::State(idle_state())));
        assert_eq!(store.activity_inputs(), None);
    }

    #[test]
    fn open_close_and_a_new_send_clear_the_terminal_phase() {
        let mut store = opened();
        store.mark_ready();
        store.seed_last_turn_phase(Some(SessionActivityPhase::Completed));
        assert_eq!(
            store.activity_inputs().expect("completed").phase,
            SessionActivityPhase::Completed
        );
        // A queued submission waits behind the current turn and keeps the phase.
        let _ = store.begin_send("queued", 2, AppDeliveryChoice::Queue);
        assert_eq!(
            store.activity_inputs().expect("completed").phase,
            SessionActivityPhase::Completed
        );
        // A turn-starting submission clears it.
        let _ = store.begin_send("start", 3, AppDeliveryChoice::Send);
        assert_ne!(
            store.activity_inputs().map(|inputs| inputs.phase),
            Some(SessionActivityPhase::Completed)
        );
        store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
        store.close();
        assert_eq!(store.activity_inputs(), None);
        store.open(&session());
        store.mark_ready();
        assert_eq!(store.activity_inputs(), None);
    }

    #[test]
    fn set_activity_round_trips_through_the_snapshot_and_bumps_only_on_change() {
        let mut store = opened();
        let projection = crate::app_state::snapshot::ActivityProjection {
            session: session(),
            route_key: "a".repeat(32),
            phase: SessionActivityPhase::Running,
            started_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            pending_count: 0,
            title: "Release checklist".into(),
            workspace_label: None,
            host_label: "Host".into(),
            agent_label: None,
        };
        let before = store.revision();
        assert!(store.set_activity(Some(projection.clone())));
        assert_eq!(store.revision(), before + 1);
        assert_eq!(store.activity(), Some(&projection));
        assert_eq!(store.snapshot().activity, Some(projection.clone()));
        // The same value is not a transition.
        let revision = store.revision();
        assert!(!store.set_activity(Some(projection)));
        assert_eq!(store.revision(), revision);
        assert!(store.set_activity(None));
        assert_eq!(store.snapshot().activity, None);
        assert!(!store.set_activity(None));
    }

    #[test]
    fn a_failed_turn_end_after_a_committed_step_reports_failed() {
        for turn_end_attempt in ["step-1", "step-2", "turn:1"] {
            let mut store = opened();
            store.mark_ready();
            store.apply_event(&conversation(ViewUpdate::State(running_state())));
            store.apply_event(&conversation(ViewUpdate::Preview {
                attempt: attempt("step-1"),
                block_id: "b1".into(),
                kind: crate::conversation::BlockKind::Text,
                text: "working".into(),
                replace: false,
                incomplete: false,
            }));
            store.apply_event(&conversation(ViewUpdate::Message {
                message: message("m-step", "working", MessageRole::Assistant, 10),
                origin: Some(attempt("step-1")),
                preview_prefix: None,
            }));
            // The turn fails after its committed step. The turn-end outcome can
            // carry the committed step's attempt id, the next attempt's id, or a
            // synthetic turn identity; all must end the turn as failed.
            store.apply_event(&conversation(ViewUpdate::AttemptEnded {
                attempt: attempt(turn_end_attempt),
                outcome: AttemptOutcome::Abandoned,
            }));
            store.apply_event(&conversation(ViewUpdate::State(idle_state())));
            assert_eq!(
                store.activity_inputs().expect("terminal activity").phase,
                SessionActivityPhase::Failed,
                "turn end {turn_end_attempt} after a committed step"
            );
            assert!(
                store.snapshot().preview.is_empty(),
                "preview cleared for {turn_end_attempt}"
            );
        }
    }

    #[test]
    fn an_armed_deferred_stop_is_carried_across_a_conversation_switch() {
        let mut store = opened();
        let submitting = session();
        let other = SessionRef::new("host", "other");
        let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
        assert!(
            !store.request_interrupt(),
            "the queued send defers its stop"
        );
        store.open(&other);
        assert!(
            store.sends.is_empty(),
            "opening another conversation resets transient send rows"
        );
        assert!(
            !store.take_carried_deferred_stop(&other, Some(&client_id), None),
            "a carried stop belongs to the submitting session only"
        );
        assert!(
            store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
            "the proof still claims the stop of the submitting session"
        );
        assert!(
            !store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
            "a carried stop is claimed once"
        );
    }

    #[test]
    fn a_carried_deferred_stop_matches_its_durable_operation_identity() {
        let mut store = opened();
        let submitting = session();
        let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
        store.set_send_operation_id(&client_id, "operation-1".into());
        assert!(!store.request_interrupt());
        store.open(&SessionRef::new("host", "other"));
        assert!(
            store.take_carried_deferred_stop(&submitting, None, Some("operation-1")),
            "a recovery proof claims the carried stop by durable operation id"
        );

        // A non-accepted proof discards its carried stop instead of leaving it
        // for a later unrelated proof.
        let second = store.begin_send("work", 2, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&SessionRef::new("host", "other"));
        store.discard_carried_deferred_stop(&submitting, Some(&second), None);
        assert!(!store.take_carried_deferred_stop(&submitting, Some(&second), None));
    }

    #[test]
    fn closing_a_conversation_drops_carried_stops() {
        let mut store = opened();
        let submitting = session();
        let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&SessionRef::new("host", "other"));
        store.close();
        assert!(
            !store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
            "a closed conversation owns no carried stop"
        );
    }

    #[test]
    fn begin_interrupt_clears_carried_stops_for_reopened_session_only() {
        let mut store = opened();
        let session_a = session();
        let session_b = SessionRef::new("host", "other");
        let send_a = store.begin_send("work a", 1, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&session_b);
        let send_b = store.begin_send("work b", 2, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&session_a);

        // A manual stop in reopened session A consumes session A's carried
        // stop so an old send receipt cannot fire a duplicate interrupt, while
        // leaving session B's carried stop intact.
        store.begin_interrupt();
        assert!(
            !store.take_carried_deferred_stop(&session_a, Some(&send_a), None),
            "manual stop must consume carried stops for the open session"
        );
        assert!(
            store.take_carried_deferred_stop(&session_b, Some(&send_b), None),
            "manual stop in session A must not clear session B's carried stop"
        );
    }

    #[test]
    fn taking_carried_stop_while_submitting_session_is_open_begins_interrupt_once() {
        let mut store = opened();
        let submitting = session();
        let other = SessionRef::new("host", "other");
        let first = store.begin_send("first", 1, AppDeliveryChoice::Send);
        let second = store.begin_send("second", 2, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&other);
        store.open(&submitting);

        assert!(
            store.take_carried_deferred_stop(&submitting, Some(&first), None),
            "first proof claims the carried stop on the reopened session"
        );
        assert!(
            store.interrupting,
            "claiming a carried stop on the open session marks interrupting"
        );
        assert_eq!(
            store.command_status(),
            AppCommandStatus::Submitted,
            "claiming a carried stop on the open session moves banner to Submitted"
        );
        assert!(
            !store.take_carried_deferred_stop(&submitting, Some(&second), None),
            "a second carried stop for the same open session must not fire a duplicate interrupt"
        );
    }

    #[test]
    fn reopened_session_live_commit_converges_carried_deferred_stop() {
        let mut store = opened();
        let submitting = session();
        let other = SessionRef::new("host", "other");
        let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&other);
        store.open(&submitting);
        assert!(store.sends.is_empty());

        assert!(
            !store.converge_send_after_live_commit(&client_id),
            "without a live commit, convergence must stay false"
        );

        let committed = message("m-live-1", "work", MessageRole::User, 10);
        store.apply_event(&conversation(ViewUpdate::Message {
            message: committed,
            origin: None,
            preview_prefix: None,
        }));

        assert!(
            store.converge_send_after_live_commit(&client_id),
            "live commit on reopened session must allow convergence even when sends is empty"
        );
        assert!(
            store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
            "carried stop is claimed after reopened live-commit convergence"
        );
        assert!(store.interrupting);
        assert_eq!(store.command_status(), AppCommandStatus::Submitted);
    }

    #[test]
    fn a_reopened_baseline_proves_a_carried_stop_only_from_a_newer_commit() {
        let mut store = opened();
        let submitting = session();
        let other = SessionRef::new("host", "other");
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-old", "work", MessageRole::User, 10),
            origin: None,
            preview_prefix: None,
        }));
        let client_id = store.begin_send("work", 20, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.open(&other);
        store.open(&submitting);
        assert!(store.sends.is_empty());
        let stale_generation = store.carried_deferred_stops[0]
            .origin_generation
            .wrapping_sub(1);
        assert!(
            !store.mark_carried_live_commit_for_session(
                &submitting,
                Some(stale_generation),
                None,
                Some("work"),
            ),
            "a live commit from a stale observation generation must not prove the carried stop"
        );

        // Reopening with only the older identical message must not prove the
        // in-flight send.
        store.apply_cached_history(&[message("m-old", "work", MessageRole::User, 10)]);
        assert!(
            !store.converge_send_after_live_commit(&client_id),
            "an older identical message must not prove the in-flight send"
        );

        // A commit after the carried baseline proves it.
        store.apply_cached_history(&[
            message("m-old", "work", MessageRole::User, 10),
            message("m-new", "work", MessageRole::User, 20),
        ]);
        assert!(
            store.converge_send_after_live_commit(&client_id),
            "a newer committed message must prove the carried send"
        );
    }

    #[test]
    fn dead_sends_clear_deferred_stop_and_never_evict_live_carried_stops() {
        let mut store = opened();
        let live_session = session();
        let live_send = store.begin_send("live", 1, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());

        // Move the live stop into carried_deferred_stops by switching away.
        let other = SessionRef::new("host", "other");
        store.open(&other);

        // Create more than CARRIED_DEFERRED_STOPS failed and rejected sends
        // that each had a deferred stop armed before failing/rejecting.
        for i in 0..=CARRIED_DEFERRED_STOPS {
            let dead_fail =
                store.begin_send(&format!("fail-{i}"), 10 + i as i64, AppDeliveryChoice::Send);
            assert!(!store.request_interrupt());
            store.fail_send(&dead_fail, &AppError::from_code("conflict"));
            assert!(
                !store.sends[store.send_index(&dead_fail).expect("send")].interrupt_after_send,
                "terminal fail_send must clear interrupt_after_send"
            );

            let dead_reject = store.begin_send(
                &format!("reject-{i}"),
                100 + i as i64,
                AppDeliveryChoice::Send,
            );
            assert!(!store.request_interrupt());
            store.apply_send_receipt(
                &dead_reject,
                &CommandHandle {
                    request_id: format!("req-{i}"),
                    command_id: format!("cmd-{i}"),
                    status: OnlineStatus::Rejected,
                    message_id: None,
                    delivery_id: None,
                    model_selection: None,
                    lifecycle_receipt: None,
                    question_receipt: None,
                },
            );
            assert!(
                !store.sends[store.send_index(&dead_reject).expect("send")].interrupt_after_send,
                "rejected send receipt must clear interrupt_after_send"
            );
        }

        // Switching again must not carry any of the dead sends or evict the
        // live carried stop.
        store.open(&SessionRef::new("host", "third"));
        assert!(
            store.take_carried_deferred_stop(&live_session, Some(&live_send), None),
            "dead failed/rejected sends must never evict a live carried stop"
        );
    }

    #[test]
    fn attachment_paths_hydrate_from_the_attachment_cache() {
        use crate::conversation::content_block;
        let mut store = opened();
        let mut message = message("m-cached", "see image", MessageRole::User, 10);
        message.blocks = vec![
            crate::conversation::ContentBlock {
                block_id: "b-text".into(),
                content: Some(content_block::Content::Text(content_block::TextContent {
                    text: "see image".into(),
                })),
            },
            crate::conversation::ContentBlock {
                block_id: "attachment-1".into(),
                content: Some(content_block::Content::Attachment(
                    content_block::AttachmentContent {
                        media_type: "image/png".into(),
                        name: "shot.png".into(),
                        size: 42,
                        available: true,
                        attachment_ref: "ref-1".into(),
                        cache_key: "content-key".into(),
                        width: 10,
                        height: 20,
                    },
                )),
            },
        ];
        store.apply_cached_history(&[message]);
        // Nothing resolved yet: the block stays idle.
        let timeline = store.snapshot().timeline;
        let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
            timeline[0].blocks.get(1).map(|block| &block.payload)
        else {
            panic!("attachment block");
        };
        assert_eq!(local_path, &None);

        let revision = store.revision();
        let resolved = "/cache/content-key.png".to_owned();
        let hydrate = |candidate: &str| (candidate == "content-key").then(|| resolved.clone());
        assert!(store.hydrate_attachment_paths(&session(), &hydrate));
        assert!(
            store.revision() > revision,
            "a hydrated block republishes the conversation"
        );
        let timeline = store.snapshot().timeline;
        let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
            timeline[0].blocks.get(1).map(|block| &block.payload)
        else {
            panic!("attachment block");
        };
        assert_eq!(local_path.as_deref(), Some("/cache/content-key.png"));
        // Idempotent: hydrating again with the same resolver changes nothing.
        let revision = store.revision();
        assert!(!store.hydrate_attachment_paths(&session(), &hydrate));
        assert_eq!(store.revision(), revision);
        // A resolver that no longer knows the copy clears the stale path.
        assert!(store.hydrate_attachment_paths(&session(), &|_| None));
        let timeline = store.snapshot().timeline;
        let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
            timeline[0].blocks.get(1).map(|block| &block.payload)
        else {
            panic!("attachment block");
        };
        assert_eq!(local_path, &None);
        // A different session never hydrates into an unopened conversation.
        let other = SessionRef::new("host", "other");
        assert!(!store.hydrate_attachment_paths(&other, &|_| Some("/cache/x".into())));
    }

    #[test]
    fn tool_result_attachment_paths_hydrate_too() {
        let mut store = opened();
        let mut message = message("m-tool", "", MessageRole::Tool, 10);
        message.blocks = vec![crate::conversation::ContentBlock {
            block_id: "tool-1".into(),
            content: Some(crate::conversation::content_block::Content::ToolActivity(
                crate::conversation::ToolActivity {
                    id: crate::conversation::ToolActivityId {
                        call_id: "call-1".into(),
                    },
                    name: "read_image".into(),
                    summary: None,
                    order: 1,
                    state: crate::conversation::ToolState::Succeeded,
                    stages: vec![crate::conversation::ToolStage::Settlement],
                    progress: None,
                    failure_code: None,
                    result: vec![crate::conversation::ToolResultPart::Attachment(
                        crate::conversation::content_block::AttachmentContent {
                            media_type: "image/jpeg".into(),
                            name: "shot.jpg".into(),
                            size: 9,
                            available: true,
                            attachment_ref: "ref-tool".into(),
                            cache_key: "tool-key".into(),
                            width: 4,
                            height: 3,
                        },
                    )],
                    outcome: crate::conversation::ToolOutcome::Succeeded,
                    attempt: None,
                    call_missing: false,
                    questions: Vec::new(),
                },
            )),
        }];
        store.apply_cached_history(&[message]);
        assert!(store.hydrate_attachment_paths(&session(), &|key| {
            (key == "tool-key").then(|| "/cache/tool-key.jpg".to_owned())
        }));
        let timeline = store.snapshot().timeline;
        let Some(crate::app_state::snapshot::BlockPayload::Tool { attachments, .. }) =
            timeline[0].blocks.first().map(|block| &block.payload)
        else {
            panic!("tool block");
        };
        assert_eq!(attachments.len(), 1);
        assert_eq!(
            attachments[0].local_path.as_deref(),
            Some("/cache/tool-key.jpg")
        );
        assert_eq!(attachments[0].cache_key, "tool-key");
    }

    // ------------------------------------------------------------------
    // Phase 2: completion + draft attachments
    // ------------------------------------------------------------------

    fn command_item(id: &str, trigger: &str, skill: bool, instant: bool) -> AppCompletionItem {
        AppCompletionItem {
            id: id.to_owned(),
            title: trigger.to_owned(),
            subtitle: "desc".to_owned(),
            trigger_name: trigger.to_owned(),
            kind: if skill {
                crate::app_state::snapshot::AppCompletionItemKind::Skill
            } else {
                crate::app_state::snapshot::AppCompletionItemKind::Command
            },
            instant,
            path: None,
        }
    }

    fn remote_item(path: &str, directory: bool) -> AppCompletionItem {
        AppCompletionItem {
            id: path.to_owned(),
            title: path.rsplit('/').next().unwrap_or(path).to_owned(),
            subtitle: path.to_owned(),
            trigger_name: String::new(),
            kind: if directory {
                crate::app_state::snapshot::AppCompletionItemKind::RemoteDirectory
            } else {
                crate::app_state::snapshot::AppCompletionItemKind::RemoteFile
            },
            instant: false,
            path: Some(path.to_owned()),
        }
    }

    fn staged_upload(id: &str, path: &str, size: u64, image: bool) -> AppDraftLocalUpload {
        AppDraftLocalUpload {
            id: id.to_owned(),
            name: "file".to_owned(),
            media_type: if image { "image/png" } else { "text/plain" }.to_owned(),
            size_bytes: size,
            kind: if image {
                crate::app_state::snapshot::AppDraftLocalUploadKind::Photo
            } else {
                crate::app_state::snapshot::AppDraftLocalUploadKind::File
            },
            staging_path: path.to_owned(),
            thumbnail_path: None,
            upload_state: AppDraftUploadState::Staged,
            error: None,
        }
    }

    #[test]
    fn composer_cursor_opens_filters_and_dismisses_completion() {
        let mut store = opened();
        let catalog = vec![
            command_item("review", "/review", true, false),
            command_item("compact", "/compact", false, true),
        ];
        store.update_composer(
            "/re".to_owned(),
            3,
            &catalog,
            true,
            AppCompletionStatus::Ready,
            Vec::new(),
        );
        let completion = store.snapshot().completion.expect("slash completion");
        assert_eq!(completion.trigger, AppCompletionTrigger::Slash);
        assert_eq!(completion.items.len(), 1);
        assert_eq!(completion.items[0].id, "review");
        assert_eq!(store.snapshot().draft.as_deref(), Some("/re"));

        // Plain text dismisses the popup and never reopens on a path.
        store.update_composer(
            "/Users/me".to_owned(),
            9,
            &catalog,
            true,
            AppCompletionStatus::Ready,
            Vec::new(),
        );
        assert!(store.snapshot().completion.is_none());

        // An `@` popup starts empty and accepts the bounded search result.
        store.update_composer(
            "see @re".to_owned(),
            7,
            &catalog,
            true,
            AppCompletionStatus::Loading,
            Vec::new(),
        );
        let completion = store.snapshot().completion.expect("at completion");
        assert_eq!(completion.trigger, AppCompletionTrigger::At);
        assert_eq!(completion.status, AppCompletionStatus::Loading);
        assert!(store.apply_completion_items(
            AppCompletionTrigger::At,
            "re",
            vec![remote_item("/work/README.md", false)],
            AppCompletionStatus::Ready,
        ));
        assert_eq!(store.snapshot().completion.expect("popup").items.len(), 1);
        // A stale query cannot repopulate the popup.
        assert!(!store.apply_completion_items(
            AppCompletionTrigger::At,
            "other",
            Vec::new(),
            AppCompletionStatus::Ready,
        ));
        assert!(store.dismiss_completion());
        assert!(!store.dismiss_completion());
    }

    #[test]
    fn committing_a_skill_inserts_the_trigger_inline_in_the_draft() {
        let mut store = opened();
        let catalog = vec![command_item("review", "/review", true, false)];
        store.update_composer(
            "/re".to_owned(),
            3,
            &catalog,
            true,
            AppCompletionStatus::Ready,
            Vec::new(),
        );
        let commit = store
            .commit_completion("review", "Host")
            .expect("skill commit");
        assert!(matches!(commit, CompletionCommit::Skill { .. }));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.draft.as_deref(), Some("/review "));
        assert!(snapshot.completion.is_none());
    }

    #[test]
    fn an_instant_command_commit_and_remote_ref_commit_project_their_payloads() {
        let mut store = opened();
        let catalog = vec![command_item("compact", "/compact", false, true)];
        store.update_composer(
            "/co".to_owned(),
            3,
            &catalog,
            true,
            AppCompletionStatus::Ready,
            Vec::new(),
        );
        let commit = store
            .commit_completion("compact", "Host")
            .expect("instant commit");
        assert!(matches!(commit, CompletionCommit::Instant { .. }));

        store.update_composer(
            "look @RE".to_owned(),
            8,
            &catalog,
            true,
            AppCompletionStatus::Ready,
            vec![remote_item("/work/README.md", false)],
        );
        let commit = store
            .commit_completion("/work/README.md", "Host")
            .expect("remote commit");
        assert!(matches!(commit, CompletionCommit::RemoteRef { .. }));
        let snapshot = store.snapshot();
        assert_eq!(snapshot.draft.as_deref(), Some("look @README.md "));
        assert!(snapshot.draft_remote_refs.is_empty());
        assert_eq!(snapshot.draft_inline_tokens.len(), 1);
        assert_eq!(
            store.commit_completion("missing", "Host"),
            None,
            "an unknown item id is a no-op"
        );
    }

    #[test]
    fn staged_uploads_are_validated_replaced_and_removed() {
        let mut store = opened();
        store
            .stage_local_upload(
                "/tmp/a.png".to_owned(),
                "a.png".to_owned(),
                "image/png".to_owned(),
                1_024,
                crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
                None,
            )
            .expect("stage image");
        assert_eq!(store.snapshot().draft_local_uploads.len(), 1);
        let id = store.snapshot().draft_local_uploads[0].id.clone();
        store
            .stage_local_upload(
                "/tmp/a.png".to_owned(),
                "renamed.png".to_owned(),
                "image/png".to_owned(),
                2_048,
                crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
                None,
            )
            .expect("restage");
        let snapshot = store.snapshot();
        assert_eq!(snapshot.draft_local_uploads.len(), 1);
        assert_eq!(snapshot.draft_local_uploads[0].id, id);
        assert_eq!(snapshot.draft_local_uploads[0].name, "renamed.png");
        assert!(store.set_upload_state(
            &id,
            AppDraftUploadState::Failed,
            Some("timeout".to_owned())
        ));
        assert!(!store.set_upload_state(
            &id,
            AppDraftUploadState::Failed,
            Some("timeout".to_owned())
        ));
        assert!(store.remove_draft_item(&id));
        assert!(!store.remove_draft_item(&id));
        assert!(store.apply_remote_browser_refs(vec![
            AppDraftRemoteRef {
                id: "r1".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "a.rs".to_owned(),
                full_path: "/work/a.rs".to_owned(),
                kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
            },
            AppDraftRemoteRef {
                id: "r2".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "b.rs".to_owned(),
                full_path: "/work/b.rs".to_owned(),
                kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
            },
        ]));
        assert_eq!(store.snapshot().draft_remote_refs.len(), 2);
        // Unchecking one item replaces the draft remote reference set.
        assert!(store.apply_remote_browser_refs(vec![AppDraftRemoteRef {
            id: "r1".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "a.rs".to_owned(),
            full_path: "/work/a.rs".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }]));
        assert_eq!(store.snapshot().draft_remote_refs.len(), 1);
        // Unchecking all items clears draft_remote_refs cleanly.
        assert!(store.apply_remote_browser_refs(Vec::new()));
        assert!(store.snapshot().draft_remote_refs.is_empty());
        assert!(store
            .stage_local_upload(
                "/tmp/big.png".to_owned(),
                "big.png".to_owned(),
                "image/png".to_owned(),
                crate::api::MAX_ATTACHMENT_IMAGE_BYTES + 1,
                crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
                None,
            )
            .is_err());
    }

    #[test]
    fn draft_documents_roundtrip_and_attachment_limits_are_enforced() {
        let mut store = opened();
        store.set_draft(Some("hello".to_owned()));
        store.apply_remote_refs(vec![AppDraftRemoteRef {
            id: "r1".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "README.md".to_owned(),
            full_path: "/work/README.md".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }]);
        let document = store.draft_document();
        assert_eq!(document.text, "hello");
        assert_eq!(document.remote_refs.len(), 1);

        let mut restored = opened();
        restored.apply_draft_document(document);
        let snapshot = restored.snapshot();
        assert_eq!(snapshot.draft.as_deref(), Some("hello"));
        assert_eq!(snapshot.draft_remote_refs.len(), 1);

        // A seeded payload is validated before submission.
        restored.seed_draft(
            Some("x".to_owned()),
            vec![staged_upload("u1", "/tmp/a", 1_024, false)],
            Vec::new(),
        );
        assert!(restored.validate_draft_attachments().is_ok());
        let mut too_many = opened();
        too_many.seed_draft(
            None,
            (0..crate::app_state::stores::draft_attachments::MAX_FILES)
                .map(|index| staged_upload(&format!("u{index}"), "/tmp/a", 1, false))
                .collect(),
            Vec::new(),
        );
        assert!(too_many.validate_draft_attachments().is_ok());
        too_many.apply_remote_refs(vec![AppDraftRemoteRef {
            id: "x".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "x".to_owned(),
            full_path: String::new(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }]);
        assert!(too_many.validate_draft_attachments().is_ok());
    }

    #[test]
    fn accepted_send_cleanup_clears_text_refs_and_uploads() {
        let mut store = opened();
        store.set_draft(Some("x".to_owned()));
        store.seed_draft(
            Some("x".to_owned()),
            vec![staged_upload("u1", "/tmp/a", 8, false)],
            vec![AppDraftRemoteRef {
                id: "r1".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "a".to_owned(),
                full_path: "/work/a".to_owned(),
                kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
            }],
        );
        let cleared = store.clear_composer_after_accepted_send();
        assert_eq!(cleared.len(), 1);
        let snapshot = store.snapshot();
        assert!(snapshot.draft.is_none());
        assert!(snapshot.draft_local_uploads.is_empty());
        assert!(snapshot.draft_remote_refs.is_empty());
        assert!(store.clear_composer_after_accepted_send().is_empty());
    }

    #[test]
    fn resend_payload_prefers_the_retained_send_and_falls_back_to_the_draft() {
        let mut store = opened();
        store.seed_draft(
            Some("draft".to_owned()),
            Vec::new(),
            vec![AppDraftRemoteRef {
                id: "r1".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "a".to_owned(),
                full_path: "/work/a".to_owned(),
                kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
            }],
        );
        let id = store.begin_send("text", 1, AppDeliveryChoice::Send);
        let draft_payload = store.resend_attachments(None);
        assert_eq!(draft_payload.remote_refs.len(), 1);
        let retained = SendAttachments {
            local_uploads: Vec::new(),
            remote_refs: vec![AppDraftRemoteRef {
                id: "r2".to_owned(),
                host_name: "Host".to_owned(),
                display_path: "b".to_owned(),
                full_path: "/work/b".to_owned(),
                kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
            }],
        };
        store.set_send_attachments(&id, retained.clone());
        assert_eq!(store.resend_attachments(Some(&id)), retained);
        assert_eq!(store.send_attachments("missing"), None);
    }
}
