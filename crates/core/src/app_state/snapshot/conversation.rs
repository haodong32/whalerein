//! Conversation timeline, live preview, queue, approvals, and questions snapshot types.

use serde::{Deserialize, Serialize};

use super::{
    AppDeliveryChoice, AppDraftInlineToken, AppDraftLocalUpload, AppDraftRemoteRef,
    ComposerCompletionSnapshot, LoadStatus, SessionConnectionPresentation, SessionRef,
};
use crate::app_state::error::AppError;

// ---------------------------------------------------------------------------
// Conversation
// ---------------------------------------------------------------------------

/// Author role of one timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ItemRole {
    User,
    Assistant,
    Tool,
    Notice,
    System,
}

/// Settlement state of one timeline item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ItemState {
    /// Confirmed by the source.
    Committed,
    /// Locally submitted, not yet confirmed.
    Pending,
    /// Submission timed out or lost connection; outcome can be checked without resending.
    Uncertain,
    /// Core proved the submission failed.
    Failed,
    /// The attempt ended without committing.
    Interrupted,
}

/// Evidence state of one tool activity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ToolRunState {
    Unknown,
    Preparing,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Abandoned,
}

/// One user-facing question prompt and its recorded answer inside a question
/// tool block (e.g. `ask_user_question`).
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ToolQuestion {
    pub id: String,
    pub question: String,
    #[serde(default)]
    pub header: Option<String>,
    #[serde(default)]
    pub options: Vec<String>,
    #[serde(default)]
    pub selected: Vec<String>,
    #[serde(default)]
    pub custom: Option<String>,
    #[serde(default)]
    pub multi_select: bool,
}

/// Typed payload of one timeline block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum BlockPayload {
    Text {
        text: String,
    },
    Reasoning {
        text: String,
    },
    Tool {
        call_id: String,
        name: String,
        summary: Option<String>,
        state: ToolRunState,
        progress: Option<String>,
        failure_code: Option<String>,
        #[serde(default)]
        output: Option<String>,
        #[serde(default)]
        questions: Vec<ToolQuestion>,
        /// Attachment parts this tool result returned, in tool-result order.
        /// They stay inside the tool row so process screenshots do not leak
        /// into the main transcript.
        #[serde(default)]
        attachments: Vec<ToolAttachment>,
    },
    Notice {
        category: String,
        state: String,
        summary: Option<String>,
        /// Collapsed attempt count when consecutive retry notices are folded into one row.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        count: Option<u32>,
    },
    Attachment {
        media_type: String,
        name: String,
        size: u64,
        available: bool,
        reference: String,
        /// Stable Host content key; empty when the Host predates it.
        #[serde(default)]
        cache_key: String,
        /// Intrinsic image width in pixels; zero when unknown.
        #[serde(default)]
        width: u32,
        /// Intrinsic image height in pixels; zero when unknown.
        #[serde(default)]
        height: u32,
        /// Verified local copy Core already holds for this content key. Core
        /// hydrates it from its own cache before the shell sees the block, so
        /// an inline image can render on the first frame after a relaunch.
        #[serde(default, skip_serializing_if = "Option::is_none")]
        local_path: Option<String>,
    },
}

/// One attachment part returned by a tool result.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ToolAttachment {
    pub media_type: String,
    pub name: String,
    pub size: u64,
    pub available: bool,
    pub reference: String,
    #[serde(default)]
    pub cache_key: String,
    #[serde(default)]
    pub width: u32,
    #[serde(default)]
    pub height: u32,
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub local_path: Option<String>,
}

/// One ordered block of a timeline item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct TimelineBlock {
    pub block_id: String,
    /// True while the block is still receiving preview deltas.
    pub streaming: bool,
    pub payload: BlockPayload,
}

/// One merged history/live/optimistic timeline item.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct TimelineItem {
    /// Committed message id, or the local optimistic id while pending.
    pub item_id: String,
    pub role: ItemRole,
    pub state: ItemState,
    pub blocks: Vec<TimelineBlock>,
    pub authored_at_unix_ms: i64,
    pub attempt_id: Option<String>,
    /// Stable client identity of an optimistic submission.
    pub client_id: Option<String>,
    /// Recoverable operation identity when this submission is in flight or uncertain.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub operation_id: Option<String>,
    /// Elapsed milliseconds from the start of the turn (preceding user message
    /// or first work step) to this committed assistant message, when known.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub turn_duration_ms: Option<u64>,
    /// Pure, UI-independent work-step classification.
    ///
    /// True for a tool row, or for an assistant message whose blocks are all
    /// reasoning/tool steps: such an item carries nothing renderable on its own,
    /// so shells fold a run of them into one work-step disclosure. Core owns the
    /// rule so iOS, Android and the CLI share one classification; the raw
    /// `timeline` stays unfolded. `turn_end` is deliberately not projected here
    /// (it depends on the folded display sequence and live preview state).
    #[serde(default)]
    pub is_work_only: bool,
}

impl TimelineItem {
    /// The pure work-only rule behind [`Self::is_work_only`].
    ///
    /// A tool row is always a work step, even when it carries no blocks (the
    /// renderer drops the empty disclosure instead). An assistant message is a
    /// work step only when it has blocks and every block is reasoning or a tool
    /// call; messages with any text/notice/attachment block stay visible rows.
    pub fn classify_work_only(&self) -> bool {
        match self.role {
            ItemRole::Tool => true,
            ItemRole::Assistant => {
                !self.blocks.is_empty()
                    && self.blocks.iter().all(|block| {
                        matches!(
                            &block.payload,
                            BlockPayload::Reasoning { .. } | BlockPayload::Tool { .. }
                        )
                    })
            }
            ItemRole::User | ItemRole::Notice | ItemRole::System => false,
        }
    }

    /// Fill the pure display markers on a freshly built item.
    pub(crate) fn with_derived_markers(mut self) -> Self {
        self.is_work_only = self.classify_work_only();
        self
    }
}

/// Reachability of the open conversation.
///
/// History alignment progress is tracked separately in `history`
/// (`history.cached` / `history.loading`), not here.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ConversationAvailability {
    #[default]
    Live,
    Reconnecting,
    HostOffline,
    AgentOffline,
    SessionDeleted,
    Unavailable,
}

/// Streaming block kind of the reply preview.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PreviewKind {
    Text,
    Reasoning,
}

/// One streaming preview block.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PreviewBlock {
    pub block_id: String,
    pub kind: PreviewKind,
    pub text: String,
    /// The preview lost a frame and the final message must repair it.
    pub incomplete: bool,
}

/// One live tool activity shown before its committed block arrives.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ToolView {
    pub call_id: String,
    pub name: String,
    pub summary: Option<String>,
    pub state: ToolRunState,
    pub progress: Option<String>,
    pub failure_code: Option<String>,
}

/// Reply currently streaming from the source.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LivePreview {
    pub attempt_id: Option<String>,
    pub blocks: Vec<PreviewBlock>,
    pub tools: Vec<ToolView>,
    pub incomplete: bool,
    /// Human-readable label of the currently running tool, computed by Core.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub active_tool_label: Option<String>,
}

impl LivePreview {
    pub fn is_empty(&self) -> bool {
        self.blocks.is_empty() && self.tools.is_empty()
    }
}

/// One queue row. Attachments are described, never fetched.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QueueItemView {
    pub item_id: String,
    pub placement: String,
    pub delivery_id: Option<String>,
    pub text: String,
    pub attachments: Vec<AttachmentSummary>,
    /// Number of attachments carried into the queue, for the queue badge.
    #[serde(default)]
    pub attachment_count: u32,
    pub actions: Vec<QueueItemAction>,
}

/// One queued attachment description.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttachmentSummary {
    pub media_type: String,
    pub name: String,
    pub size: u64,
    pub available: bool,
}

/// Queue mutation the source advertises for one item.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum QueueItemAction {
    Edit,
    Remove,
    Promote,
}

/// Source queue observation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QueueView {
    pub available: bool,
    pub running: bool,
    pub items: Vec<QueueItemView>,
}

/// One approval as rendered by the client.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ApprovalItem {
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub state: String,
    pub decision: String,
    pub instance_id: String,
    pub review_action: String,
    pub review_target: String,
    pub review_impact: String,
    /// `complete`, `incomplete` or `unavailable`.
    pub review_availability: String,
    /// True when the approval is pending and may be acted on by the client.
    #[serde(default)]
    pub actionable: bool,
}

impl ApprovalItem {
    /// Only a pending approval with reviewed facts may be acted on.
    pub fn is_actionable(&self) -> bool {
        self.state.eq_ignore_ascii_case("APPROVAL_STATE_PENDING")
    }
}

/// Readiness of the question facet.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppQuestionFreshness {
    Loading,
    Current,
    Stale,
    Unavailable,
    Unsupported,
}

/// One selectable question option.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionOptionView {
    pub label: String,
    pub description: Option<String>,
}

/// One question inside a batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionItemView {
    pub id: String,
    pub question: String,
    pub detail: Option<String>,
    pub header: Option<String>,
    pub options: Vec<AppQuestionOptionView>,
    pub multi_select: bool,
}

/// One answerable question batch.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionBatchView {
    pub batch_id: String,
    pub phase: String,
    pub answerable: bool,
    /// True when the batch is open and supports protocol-level cancellation.
    #[serde(default)]
    pub can_cancel: bool,
    pub content_unavailable: bool,
    pub questions: Vec<AppQuestionItemView>,
    /// Opaque identity for the Host-validated guard (`session_id`,
    /// `source_epoch`, `version`, `phase`, `digest`). Editable UI state is keyed
    /// on this token so the same `batch_id` with a new guard starts empty.
    #[serde(default)]
    pub guard_token: String,
}

/// Whole question facet for the open conversation.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppQuestionsView {
    pub freshness: AppQuestionFreshness,
    pub error: Option<AppError>,
    pub batches: Vec<AppQuestionBatchView>,
}

impl Default for AppQuestionsView {
    fn default() -> Self {
        Self {
            freshness: AppQuestionFreshness::Loading,
            error: None,
            batches: Vec::new(),
        }
    }
}

/// One answer supplied by the user.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QuestionAnswerInput {
    pub id: String,
    pub selected: Vec<String>,
    pub custom: Option<String>,
}

/// Lifecycle of the most recent send/stop command.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AppCommandStatus {
    Idle,
    Submitted,
    Accepted,
    Settled,
    Uncertain,
    Rejected,
}

/// Command lifecycle rendered by the composer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppCommandView {
    pub status: AppCommandStatus,
    pub command_id: Option<String>,
    pub request_id: Option<String>,
    pub message_id: Option<String>,
    pub delivery: Option<AppDeliveryChoice>,
    pub error: Option<AppError>,
    /// The send settled but reading its exact reply content failed.
    pub reply_error: Option<AppError>,
}

impl Default for AppCommandView {
    fn default() -> Self {
        Self {
            status: AppCommandStatus::Idle,
            command_id: None,
            request_id: None,
            message_id: None,
            delivery: None,
            error: None,
            reply_error: None,
        }
    }
}

/// Older-history traversal state.
///
/// Defaults conservatively (`has_more: false`) until the first history
/// response arrives so shells do not advertise an actionable load prematurely.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct HistoryView {
    pub loading: bool,
    /// The visible window came from the Host-scoped transcript cache.
    pub cached: bool,
    pub has_more: bool,
    /// True when older history can currently be fetched (live, has_more, not loading).
    #[serde(default)]
    pub can_load_older: bool,
    pub complete: bool,
    /// The transcript window reached its memory budget, so older pages stay
    /// unloaded until the conversation is reopened. Distinct from `has_more`:
    /// older history exists, it is just not retained in memory.
    #[serde(default, skip_serializing_if = "is_false")]
    pub window_capped: bool,
    pub error: Option<AppError>,
}

fn is_false(value: &bool) -> bool {
    !*value
}

/// Live observation state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WatchView {
    pub live: bool,
    pub ended: bool,
    pub reconnecting: bool,
}

/// State of the native quiescence wait for the open conversation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum WaitPhase {
    #[default]
    Idle,
    Waiting,
    Quiescent,
    ApprovalInput,
    QuestionInput,
    TimedOut,
    Cancelled,
    Failed,
}

/// One wait observation; `wait_id` is set only while a wait is active.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct WaitView {
    pub phase: WaitPhase,
    pub wait_id: Option<String>,
}

/// Everything the composer needs to decide which controls to show.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ComposerCapabilities {
    pub can_send: bool,
    pub can_interrupt: bool,
    /// True while an interrupt command is currently in flight.
    #[serde(default)]
    pub interrupting: bool,
    /// True when the conversation is offline/paused and can be reconnected.
    #[serde(default)]
    pub can_reconnect: bool,
    pub can_approve: bool,
    pub can_answer_questions: bool,
    pub can_read_queue: bool,
    pub can_edit_queue: bool,
    pub can_remove_queue: bool,
    pub can_promote_queue: bool,
    pub can_fork: bool,
    pub can_select_model: bool,
    pub attachments: bool,
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
}

/// Delivery choices plus the selected one.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DeliverySelection {
    pub choices: Vec<AppDeliveryChoice>,
    pub default_choice: Option<AppDeliveryChoice>,
    /// The user's last explicit composer choice; it never implies a policy
    /// decision on its own.
    pub selected: Option<AppDeliveryChoice>,
    /// Mode a new submission uses while the Agent is running: the instance's
    /// configured running preference when the source advertises it, otherwise
    /// the source's projected default mode.
    #[serde(default)]
    pub running: Option<AppDeliveryChoice>,
    /// Mode a new submission uses while the Agent is idle.
    #[serde(default)]
    pub idle: Option<AppDeliveryChoice>,
}

/// A workspace traffic quota block that stopped a command submission.
///
/// Core never retries a quota-blocked submission on its own. The composer keeps
/// its draft and shows this state until a later submission starts.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct QuotaState {
    /// Absolute Unix time in milliseconds after which a new submission can
    /// succeed. `None` when Access did not say when the quota resets.
    pub retry_at_unix_ms: Option<u64>,
}

/// Another session of the active Host that currently waits for the user.
///
/// Projected by Core from the Host-scoped session inventory so the timeline
/// screen never joins the session list itself: the shell renders this as a
/// "next session needs you" affordance and opens `session` on tap.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AttentionSessionTarget {
    pub session: SessionRef,
    pub title: String,
}

/// Conversation snapshot rendered by the timeline screen.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ConversationSnapshot {
    pub revision: u64,
    /// Monotonic identity of the current open lifecycle. A scoped action must
    /// present the generation it was captured for; closing, pausing, or
    /// reopening the conversation invalidates earlier generations.
    #[serde(default)]
    pub generation: u64,
    pub session: Option<SessionRef>,
    pub status: LoadStatus,
    pub error: Option<AppError>,
    /// Reachability of the Host and Agent owning this conversation.
    pub availability: ConversationAvailability,
    /// Unified connection presentation for the conversation page: the shared
    /// transport state plus this page's own alignment progress (`Syncing`).
    #[serde(default)]
    pub connection_presentation: SessionConnectionPresentation,
    /// Display name of the owning Agent, when known.
    pub agent_name: Option<String>,
    /// Product presentation key of the owning Agent (`codex`, `dsh`, ...).
    #[serde(default)]
    pub agent_origin: Option<String>,
    /// Resolved display title for the navigation bar.
    ///
    /// Core resolves it from the visible switcher row, the loaded session
    /// detail read and the persisted last-session title, so the timeline screen
    /// no longer joins the session list, management and shell stores.
    #[serde(default)]
    pub title: Option<String>,
    /// Folder name of the session's working directory, from the visible
    /// switcher row. `None` when the session has no workspace.
    #[serde(default)]
    pub workspace_name: Option<String>,
    /// True when the owning Host exposes more than one Agent, which is when the
    /// timeline subtitle names the owning Agent.
    #[serde(default)]
    pub is_multi_agent: bool,
    /// Fork is offered for this conversation. Mirrors
    /// `composer.can_fork` for the open conversation and stays false until the
    /// snapshot describes a session.
    #[serde(default)]
    pub can_fork: bool,
    /// Whether the Agent is actively running a turn in this session.
    #[serde(default)]
    pub running: bool,
    /// Whether the Agent is actively working on a confirmed turn and not
    /// waiting on pending user input (approvals/questions).
    ///
    /// False while a local optimistic send is still in flight to the Host, so
    /// clients do not show a "Working..." indicator before the message is sent.
    #[serde(default)]
    pub working: bool,
    pub timeline: Vec<TimelineItem>,
    pub preview: LivePreview,
    /// Persisted composer draft for the open session.
    pub draft: Option<String>,
    /// Target UTF-16 caret offset after Core rewrites `draft` (for example
    /// committing a completion or drilling into a folder in the middle of a
    /// sentence). `None` when the shell owns the caret.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub draft_cursor_utf16: Option<u32>,
    /// Unified `/` and `@` completion popup, when one is open.
    #[serde(default)]
    pub completion: Option<ComposerCompletionSnapshot>,
    /// Staged local attachments of the composer draft.
    #[serde(default)]
    pub draft_local_uploads: Vec<AppDraftLocalUpload>,
    /// Remaining local image slots allowed for this draft (derived from Core's
    /// attachment policy so shells never hardcode the image cap).
    #[serde(default)]
    pub remaining_image_slots: u32,
    /// Remote Host references of the composer draft.
    #[serde(default)]
    pub draft_remote_refs: Vec<AppDraftRemoteRef>,
    /// Recognized inline `/command` or `/skill` tokens inside `draft`.
    #[serde(default)]
    pub draft_inline_tokens: Vec<AppDraftInlineToken>,
    pub composer: ComposerCapabilities,
    pub delivery: DeliverySelection,
    pub queue: Option<QueueView>,
    pub queue_status: LoadStatus,
    pub queue_error: Option<AppError>,
    pub approvals: Vec<ApprovalItem>,
    /// True once the live observation's bounded approval query has completed at
    /// least once for the current open/reconnect lifecycle.
    #[serde(default)]
    pub approvals_loaded: bool,
    pub questions: AppQuestionsView,
    pub command: AppCommandView,
    /// Set while a quota block holds back the last submission; the draft is
    /// kept and nothing is retried automatically.
    #[serde(default)]
    pub quota: Option<QuotaState>,
    pub history: HistoryView,
    pub watch: WatchView,
    pub wait: WaitView,
    /// Authoritative session activity for the open conversation.
    ///
    /// `None` when no conversation is open, or while the focused session is
    /// idle and never ran a turn (historical idle).
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub activity: Option<super::ActivityProjection>,
    /// Another session of the active Host whose turn waits for user
    /// confirmation (a pending approval or question batch).
    ///
    /// Resolved from the Host-scoped, unfiltered session inventory, ordered by
    /// most recently updated. `None` when the open session is the only one
    /// needing confirmation. The projection reflects the inventory already
    /// loaded for the current Host; there is no background polling while the
    /// conversation page stays open.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub next_attention_session: Option<AttentionSessionTarget>,
}
