//! Shared, transport-independent provisional conversation state.
//! Sync owns durable writes; consumers receive typed display-neutral updates.
//!
//! The types in this module are Core-owned client values. Protocol-generated
//! message types are imported privately and converted at this boundary, so no
//! wire type appears in the public API.
use crate::api::{CoreError, CoreResult};
use std::collections::{BTreeMap, HashMap, HashSet, VecDeque};
use std::time::{Duration, Instant};
use whalerein_proto::{live_frame, LiveFrame, MessageUpsert};

pub use crate::session::SessionKey;

/// Classification of a history-unavailable code at the Core boundary.
///
/// Transport/watch interruptions can clear on a live event; a retained failure
/// means the initial history baseline never loaded and only a real snapshot or
/// cached baseline may clear it. Both the observation publisher and the
/// conversation store use this single classification.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum HistoryUnavailability {
    Transport,
    Retained,
}

impl HistoryUnavailability {
    pub(crate) fn from_code(code: &str) -> Self {
        match code {
            "host_offline" | "not_paired" | "observation_interrupted" => Self::Transport,
            _ => Self::Retained,
        }
    }
}

/// Whether a conversation has a usable history baseline. `Unavailable` marks a
/// retained initial history failure that only a snapshot or cached baseline may
/// clear; every other state, including a transport-degraded load, is usable.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub(crate) enum HistoryAvailability {
    #[default]
    Available,
    Unavailable,
}

/// Generates one Core-owned enum with the wire label and numeric mapping.
/// Unknown values are interpreted by the caller-supplied closure so an outcome
/// can fall back to `Unspecified` while other enums report `Err`.
macro_rules! core_enum {
    (
        $(#[$meta:meta])*
        $name:ident {
            $($variant:ident = $value:expr => $label:literal),+ $(,)?
        },
        $unknown:expr
    ) => {
        $(#[$meta])*
        #[derive(
            Debug,
            Clone,
            Copy,
            PartialEq,
            Eq,
            Hash,
            PartialOrd,
            Ord,
            serde::Serialize,
            serde::Deserialize,
        )]
        #[repr(i32)]
        pub enum $name {
            $($variant = $value),+
        }
        impl Default for $name {
            fn default() -> Self {
                Self::Unspecified
            }
        }
        impl $name {
            /// Stable display label used by client output.
            pub fn as_str_name(&self) -> &'static str {
                match self {
                    $(Self::$variant => $label),+
                }
            }
            /// Parses a stable display label.
            pub fn from_str_name(value: &str) -> Option<Self> {
                match value {
                    $($label => Some(Self::$variant)),+,
                    _ => None,
                }
            }
        }
        impl TryFrom<i32> for $name {
            type Error = i32;
            fn try_from(value: i32) -> Result<Self, Self::Error> {
                match value {
                    $($value => Ok(Self::$variant)),+,
                    other => ($unknown)(other),
                }
            }
        }
    };
}

core_enum!(
    /// Normalized author role of a committed conversation message.
    MessageRole {
        Unspecified = 0 => "MESSAGE_ROLE_UNSPECIFIED",
        User = 1 => "USER",
        Assistant = 2 => "ASSISTANT",
        Tool = 3 => "TOOL",
        Notice = 4 => "NOTICE",
        Context = 5 => "CONTEXT",
        Unknown = 6 => "UNKNOWN",
    },
    Err
);

impl MessageRole {
    /// Only genuine user authorship may enter the user lane. Context and
    /// unknown classifications are sanitized at the wire boundary.
    pub fn is_user(self) -> bool {
        matches!(self, Self::User)
    }
}

core_enum!(
    /// Normalized phase of the Source's current run.
    RunPhase {
        Unspecified = 0 => "RUN_PHASE_UNSPECIFIED",
        Idle = 1 => "IDLE",
        Running = 2 => "RUNNING",
        Stopping = 3 => "STOPPING",
        SourceUnavailable = 4 => "SOURCE_UNAVAILABLE",
    },
    Err
);

core_enum!(
    /// Terminal state of one live attempt.
    AttemptOutcome {
        Unspecified = 0 => "ATTEMPT_OUTCOME_UNSPECIFIED",
        Committed = 1 => "COMMITTED",
        Abandoned = 2 => "ABANDONED",
        Interrupted = 3 => "INTERRUPTED",
        AttemptFailed = 4 => "ATTEMPT_FAILED",
    },
    |_| Ok(AttemptOutcome::Unspecified)
);

core_enum!(
    /// Operator-visible state of one approval request.
    ApprovalState {
        Unspecified = 0 => "APPROVAL_STATE_UNSPECIFIED",
        Pending = 1 => "APPROVAL_STATE_PENDING",
        Approved = 2 => "APPROVAL_STATE_APPROVED",
        Rejected = 3 => "APPROVAL_STATE_REJECTED",
        Expired = 4 => "APPROVAL_STATE_EXPIRED",
        Unavailable = 5 => "APPROVAL_STATE_UNAVAILABLE",
    },
    Err
);

core_enum!(
    /// Recorded decision for one approval request.
    ApprovalDecision {
        Unspecified = 0 => "APPROVAL_DECISION_UNSPECIFIED",
        Approve = 1 => "APPROVAL_DECISION_APPROVE",
        Reject = 2 => "APPROVAL_DECISION_REJECT",
    },
    Err
);

core_enum!(
    /// Checked kind of one live or committed content block. A reader never
    /// merges reasoning into an answer block or the reverse.
    BlockKind {
        Unspecified = 0 => "BLOCK_KIND_UNSPECIFIED",
        Text = 1 => "TEXT",
        Reasoning = 2 => "REASONING",
    },
    Err
);

core_enum!(
    /// Evidenced stage of one Source tool call, in ascending order.
    ToolStage {
        Unspecified = 0 => "TOOL_STAGE_UNSPECIFIED",
        Preparation = 1 => "PREPARATION",
        Execution = 2 => "EXECUTION",
        Progress = 3 => "PROGRESS",
        Settlement = 4 => "SETTLEMENT",
    },
    |_| Ok(ToolStage::Unspecified)
);

core_enum!(
    /// Evidenced terminal outcome of one Source tool call.
    ToolOutcome {
        Unspecified = 0 => "TOOL_OUTCOME_UNSPECIFIED",
        Succeeded = 1 => "SUCCEEDED",
        Failed = 2 => "FAILED",
        Interrupted = 3 => "INTERRUPTED",
        Unknown = 4 => "UNKNOWN",
    },
    |_| Ok(ToolOutcome::Unspecified)
);

core_enum!(
    /// Stable Source notice category.
    NoticeCategory {
        Unspecified = 0 => "NOTICE_CATEGORY_UNSPECIFIED",
        Retry = 1 => "RETRY",
        MaxOutput = 2 => "MAX_OUTPUT",
        Compaction = 3 => "COMPACTION",
        Command = 4 => "COMMAND",
        Context = 5 => "CONTEXT",
        Omission = 6 => "OMISSION",
        UnsupportedContent = 7 => "UNSUPPORTED_CONTENT",
        Turn = 8 => "TURN",
    },
    Err
);

core_enum!(
    /// State established by the Source for one notice.
    NoticeState {
        Unspecified = 0 => "NOTICE_STATE_UNSPECIFIED",
        Scheduled = 1 => "SCHEDULED",
        Started = 2 => "STARTED",
        Cancelled = 3 => "CANCELLED",
        Completed = 4 => "COMPLETED",
        Failed = 5 => "FAILED",
        Reached = 6 => "REACHED",
    },
    |_| Ok(NoticeState::Unspecified)
);

/// Identity of one live or committed attempt within an epoch.
#[derive(Debug, Clone, PartialEq, Eq, Hash, Default)]
pub struct AttemptRef {
    pub live_epoch: String,
    pub attempt_id: String,
}

/// One tool-call identity scoped to its Source session.
#[derive(Debug, Clone, PartialEq, Eq, Hash, PartialOrd, Ord, Default)]
pub struct ToolActivityId {
    pub call_id: String,
}

/// Core-normalized state of one tool activity. `Abandoned` is assigned only
/// when the producing Attempt ended without settlement and had preparation
/// alone.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Default, PartialOrd, Ord)]
pub enum ToolState {
    #[default]
    Unknown,
    Preparing,
    Running,
    Succeeded,
    Failed,
    Interrupted,
    Abandoned,
}

impl ToolState {
    pub fn is_settled(self) -> bool {
        matches!(self, Self::Succeeded | Self::Failed | Self::Interrupted)
    }
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Unknown => "unknown",
            Self::Preparing => "preparing",
            Self::Running => "running",
            Self::Succeeded => "succeeded",
            Self::Failed => "failed",
            Self::Interrupted => "interrupted",
            Self::Abandoned => "abandoned",
        }
    }
}

/// One ordered, displayable part of a settled tool result.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum ToolResultPart {
    Text(String),
    Attachment(content_block::AttachmentContent),
}

#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolQuestionPrompt {
    pub id: String,
    pub question: String,
    pub header: Option<String>,
    pub options: Vec<String>,
    pub multi_select: bool,
}

/// One Source tool call activity. Core merges every occurrence by `call_id`
/// into exactly one value per session.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ToolActivity {
    pub id: ToolActivityId,
    pub name: String,
    pub summary: Option<String>,
    /// Earliest available committed occurrence order within the folded view.
    pub order: u64,
    pub state: ToolState,
    pub stages: Vec<ToolStage>,
    pub progress: Option<String>,
    pub failure_code: Option<String>,
    pub result: Vec<ToolResultPart>,
    pub outcome: ToolOutcome,
    pub attempt: Option<AttemptRef>,
    /// True when the first observed occurrence proved a result without the
    /// corresponding call record.
    pub call_missing: bool,
    pub questions: Vec<ToolQuestionPrompt>,
}

impl ToolActivity {
    fn derived_state(&self) -> ToolState {
        if self.state == ToolState::Abandoned {
            return ToolState::Abandoned;
        }
        match self.outcome {
            ToolOutcome::Succeeded => return ToolState::Succeeded,
            ToolOutcome::Failed => return ToolState::Failed,
            ToolOutcome::Interrupted => return ToolState::Interrupted,
            _ => {}
        }
        if self.stages.contains(&ToolStage::Settlement) || !self.result.is_empty() {
            return ToolState::Unknown;
        }
        if self.stages.contains(&ToolStage::Execution) || self.progress.is_some() {
            return ToolState::Running;
        }
        if self.stages.contains(&ToolStage::Preparation) {
            return ToolState::Preparing;
        }
        ToolState::Unknown
    }

    fn has_settlement(&self) -> bool {
        self.state.is_settled()
            || self.outcome != ToolOutcome::Unspecified
            || self.stages.contains(&ToolStage::Settlement)
            || !self.result.is_empty()
    }

    fn merge_occurrence(&mut self, mut incoming: ToolActivity) {
        let already_settled = self.has_settlement();
        let incoming_settled = incoming.has_settlement();
        for stage in incoming.stages.drain(..) {
            if !self.stages.contains(&stage) {
                self.stages.push(stage);
            }
        }
        self.stages.sort_unstable();
        self.stages.dedup();
        if self.name.is_empty() && !incoming.name.is_empty() {
            self.name = incoming.name;
        }
        if incoming.summary.is_some() {
            self.summary = incoming.summary;
        }
        if incoming.outcome != ToolOutcome::Unspecified
            && (incoming.outcome != ToolOutcome::Unknown
                || !already_settled
                || self.outcome == ToolOutcome::Unspecified)
        {
            self.outcome = incoming.outcome;
        }
        // A proven result is never removed by a late dispatch, progress or
        // preparation occurrence. A settled later occurrence may replace it.
        if !incoming.result.is_empty() && (incoming_settled || self.result.is_empty()) {
            self.result = incoming.result;
        }
        if incoming_settled {
            self.progress = None;
        } else if !already_settled && incoming.progress.is_some() {
            self.progress = incoming.progress;
        }
        if incoming.failure_code.is_some() && (incoming_settled || self.failure_code.is_none()) {
            self.failure_code = incoming.failure_code;
        }
        if self.attempt.is_none() {
            self.attempt = incoming.attempt;
        }
        if self.questions.is_empty() && !incoming.questions.is_empty() {
            self.questions = incoming.questions;
        }
        self.call_missing |= incoming.call_missing;
        if self.state != ToolState::Abandoned || incoming_settled {
            // A later proven result can settle a retried call whose earlier
            // occurrence was abandoned with preparation alone.
            self.state = ToolState::Unknown;
            self.state = self.derived_state();
        }
        if self.state.is_settled() {
            self.progress = None;
        }
    }
}

/// The single tool-call reducer. A view folds every committed occurrence
/// through it; consumers never correlate native records themselves.
#[derive(Debug, Clone, Default)]
pub struct ToolActivities {
    items: BTreeMap<String, ToolActivity>,
    next_order: u64,
}

impl ToolActivities {
    /// Merge one occurrence and return the canonical activity. Idempotent for
    /// repeated occurrences.
    pub fn merge(&mut self, mut activity: ToolActivity) -> &ToolActivity {
        let call_id = activity.id.call_id.clone();
        if let Some(existing) = self.items.get_mut(&call_id) {
            activity.order = existing.order;
            existing.merge_occurrence(activity);
        } else {
            self.next_order += 1;
            activity.order = self.next_order;
            if !activity.stages.contains(&ToolStage::Preparation)
                && !activity.stages.contains(&ToolStage::Execution)
            {
                // A result, progress or settlement occurrence without its call
                // record still produces a usable settled activity.
                activity.call_missing = true;
            }
            activity.state = activity.derived_state();
            if activity.state.is_settled() {
                activity.progress = None;
            }
            self.items.insert(call_id.clone(), activity);
        }
        self.items.get(&call_id).expect("just inserted")
    }

    /// Fold a page or message's activities through the same reducer.
    pub fn absorb(&mut self, items: impl IntoIterator<Item = ToolActivity>) {
        for activity in items {
            self.merge(activity);
        }
    }

    /// Activities in earliest committed occurrence order.
    pub fn ordered(&self) -> Vec<&ToolActivity> {
        let mut items: Vec<_> = self.items.values().collect();
        items.sort_by_key(|activity| activity.order);
        items
    }

    pub fn get(&self, call_id: &str) -> Option<&ToolActivity> {
        self.items.get(call_id)
    }

    pub fn len(&self) -> usize {
        self.items.len()
    }

    pub fn is_empty(&self) -> bool {
        self.items.is_empty()
    }

    /// Mark preparation-only activities owned by an abandoned or interrupted
    /// Attempt. Executed or settled activities are retained.
    pub fn abandon_attempt(&mut self, attempt: &AttemptRef) {
        for activity in self.items.values_mut() {
            if activity.attempt.as_ref() != Some(attempt) {
                continue;
            }
            if activity.state == ToolState::Preparing && activity.result.is_empty() {
                activity.state = ToolState::Abandoned;
                activity.progress = None;
            }
        }
    }
}

/// Content families carried by a committed conversation block.
pub mod content_block {
    use super::{NoticeCategory, NoticeState, ToolActivity};

    /// Plain assistant or user text.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct TextContent {
        pub text: String,
    }

    /// Displayable reasoning content. It is ordered alongside text blocks and
    /// keeps its own committed block identity.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct ReasoningContent {
        pub text: String,
    }

    /// A display-neutral notice from the Source.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct NoticeContent {
        pub category: NoticeCategory,
        pub state: NoticeState,
        pub summary: Option<String>,
    }

    /// Reference to an attachment that may not be locally available.
    #[derive(Debug, Clone, PartialEq, Eq, Default)]
    pub struct AttachmentContent {
        pub media_type: String,
        pub name: String,
        pub size: u64,
        pub available: bool,
        /// Opaque Source occurrence reference; never bytes.
        pub attachment_ref: String,
        /// Host-derived stable content key. Empty for an old Host that predates
        /// it; a client then falls back to the occurrence reference.
        pub cache_key: String,
        /// Intrinsic image width in pixels; zero when the Source did not
        /// declare it.
        pub width: u32,
        /// Intrinsic image height in pixels; zero when unknown.
        pub height: u32,
    }

    /// One typed block payload.
    #[derive(Debug, Clone, PartialEq, Eq)]
    pub enum Content {
        Text(TextContent),
        ToolActivity(ToolActivity),
        Notice(NoticeContent),
        Attachment(AttachmentContent),
        Reasoning(ReasoningContent),
    }
}

/// One ordered block of a committed conversation message.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ContentBlock {
    pub block_id: String,
    pub content: Option<content_block::Content>,
}

/// One committed conversation message in display-neutral form.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ConversationMessage {
    pub message_id: String,
    pub role: MessageRole,
    pub blocks: Vec<ContentBlock>,
    pub authored_at_unix_ms: i64,
    pub delivery_id: Option<String>,
}

/// One typed notice with its ordered placement.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct Notice {
    pub message_id: String,
    pub block_id: String,
    /// Zero-based block position within the committed message.
    pub position: usize,
    pub category: NoticeCategory,
    pub state: NoticeState,
    pub summary: Option<String>,
}

impl ConversationMessage {
    /// Typed notices in Source order.
    pub fn notices(&self) -> Vec<Notice> {
        self.blocks
            .iter()
            .enumerate()
            .filter_map(|(position, block)| {
                let Some(content_block::Content::Notice(notice)) = &block.content else {
                    return None;
                };
                Some(Notice {
                    message_id: self.message_id.clone(),
                    block_id: block.block_id.clone(),
                    position,
                    category: notice.category,
                    state: notice.state,
                    summary: notice.summary.clone(),
                })
            })
            .collect()
    }

    /// Tool occurrences in committed block order. Fold them through
    /// [`ToolActivities`] when a consumer needs the canonical activity set.
    pub fn tool_activities(&self) -> Vec<ToolActivity> {
        self.blocks
            .iter()
            .filter_map(|block| match &block.content {
                Some(content_block::Content::ToolActivity(activity)) => Some(activity.clone()),
                _ => None,
            })
            .collect()
    }
}

/// One approval request as exposed to a client.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct Approval {
    pub approval_id: String,
    pub session_id: String,
    pub tool_name: String,
    pub call_id: String,
    pub reason: String,
    pub digest: Vec<u8>,
    pub version: i64,
    pub expires_at_unix_ms: i64,
    pub state: ApprovalState,
    pub decision: ApprovalDecision,
    /// Opaque public instance id that owns this routed approval.
    pub instance_id: String,
    /// Bounded, credential-masked review fact projected by the Host.
    ///
    /// Empty means the Host supplied no such fact; consumers render the value
    /// as-is and never reconstruct it from the tool name, reason or raw
    /// arguments.
    pub review_action: String,
    /// Bounded, credential-masked review fact projected by the Host.
    pub review_target: String,
    /// Bounded, credential-masked review fact projected by the Host.
    pub review_impact: String,
    /// Lowercase review availability token: `complete`, `incomplete` or
    /// `unavailable`. Anything this build cannot establish is `unavailable`.
    pub review_availability: String,
}

/// Map the wire review availability to its canonical lowercase client token.
///
/// An unspecified or unknown value never claims completeness. Both map to
/// `unavailable` so a client hides review facts and withholds Allow.
pub(crate) fn review_availability_token(value: i32) -> &'static str {
    use whalerein_proto::ApprovalReviewAvailability as Proto;
    match Proto::try_from(value) {
        Ok(Proto::ApprovalReviewComplete) => "complete",
        Ok(Proto::ApprovalReviewIncomplete) => "incomplete",
        _ => "unavailable",
    }
}

/// Normalized watch state for one session.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct SessionState {
    pub session: Option<SessionKey>,
    pub live_epoch: String,
    pub revision: i64,
    pub history_head: String,
    pub projection_id: String,
    pub run_phase: RunPhase,
    pub approvals: Vec<Approval>,
    /// True once the observation's bounded `ApprovalList` read has succeeded
    /// for the emitted state, distinguishing "authoritatively zero pending
    /// approvals" from an initial attach state whose approval read is still in
    /// flight or pending retry.
    pub approvals_loaded: bool,
}

impl From<whalerein_proto::AttemptRef> for AttemptRef {
    fn from(value: whalerein_proto::AttemptRef) -> Self {
        Self {
            live_epoch: value.live_epoch,
            attempt_id: value.attempt_id,
        }
    }
}

impl From<whalerein_proto::TextContent> for content_block::TextContent {
    fn from(value: whalerein_proto::TextContent) -> Self {
        Self { text: value.text }
    }
}

impl From<whalerein_proto::ReasoningContent> for content_block::ReasoningContent {
    fn from(value: whalerein_proto::ReasoningContent) -> Self {
        Self { text: value.text }
    }
}

impl From<whalerein_proto::AttachmentContent> for content_block::AttachmentContent {
    fn from(value: whalerein_proto::AttachmentContent) -> Self {
        Self {
            media_type: value.media_type,
            name: value.name,
            size: value.size,
            available: value.available,
            attachment_ref: value.attachment_ref,
            cache_key: value.cache_key,
            width: value.width,
            height: value.height,
        }
    }
}

fn notice_from_wire(value: whalerein_proto::NoticeContent) -> Option<content_block::NoticeContent> {
    let category = NoticeCategory::try_from(value.category).ok()?;
    if category == NoticeCategory::Unspecified {
        return None;
    }
    Some(content_block::NoticeContent {
        category,
        state: NoticeState::try_from(value.state).unwrap_or_default(),
        summary: value.summary,
    })
}

fn tool_part_from_wire(value: whalerein_proto::ToolResultPart) -> Option<ToolResultPart> {
    use whalerein_proto::tool_result_part::Content as Wire;
    match value.content? {
        Wire::Text(text) => Some(ToolResultPart::Text(text.text)),
        Wire::Attachment(attachment) => Some(ToolResultPart::Attachment(attachment.into())),
    }
}

fn tool_activity_from_wire(value: whalerein_proto::ToolActivity) -> Option<ToolActivity> {
    if value.call_id.is_empty() || value.call_id.len() > 128 {
        return None;
    }
    let stages = value
        .stages
        .into_iter()
        .filter_map(|stage| ToolStage::try_from(stage).ok())
        .filter(|stage| *stage != ToolStage::Unspecified)
        .collect::<Vec<_>>();
    let result = value
        .result
        .into_iter()
        .filter_map(tool_part_from_wire)
        .collect();
    let questions = value
        .questions
        .into_iter()
        .map(|item| ToolQuestionPrompt {
            id: item.id,
            question: item.question,
            header: item.header,
            options: item.options.into_iter().map(|opt| opt.label).collect(),
            multi_select: item.multi_select,
        })
        .collect();
    let outcome = ToolOutcome::try_from(value.outcome).unwrap_or_default();
    let mut activity = ToolActivity {
        id: ToolActivityId {
            call_id: value.call_id,
        },
        name: value.name,
        summary: value.summary,
        order: 0,
        state: ToolState::Unknown,
        stages,
        progress: value.progress,
        failure_code: value.failure_code,
        result,
        outcome,
        attempt: None,
        call_missing: false,
        questions,
    };
    activity.state = activity.derived_state();
    Some(activity)
}

fn block_from_wire(value: whalerein_proto::ContentBlock) -> Option<ContentBlock> {
    use whalerein_proto::content_block::Content as Wire;
    let content = match value.content? {
        Wire::Text(text) => content_block::Content::Text(text.into()),
        Wire::Reasoning(reasoning) => content_block::Content::Reasoning(reasoning.into()),
        Wire::ToolActivity(activity) => {
            content_block::Content::ToolActivity(tool_activity_from_wire(activity)?)
        }
        Wire::Notice(notice) => content_block::Content::Notice(notice_from_wire(notice)?),
        Wire::Attachment(attachment) => content_block::Content::Attachment(attachment.into()),
    };
    Some(ContentBlock {
        block_id: value.block_id,
        content: Some(content),
    })
}

fn role_from_wire(value: i32) -> MessageRole {
    match MessageRole::try_from(value) {
        Ok(MessageRole::Unspecified) | Err(_) => MessageRole::Unknown,
        Ok(role) => role,
    }
}

/// Normalize one canonical committed message. Context and unknown authorship
/// keep only an approved context or omission notice; every body is discarded so
/// private or unclassified material cannot enter the user lane.
impl From<whalerein_proto::ConversationMessage> for ConversationMessage {
    fn from(value: whalerein_proto::ConversationMessage) -> Self {
        let role = role_from_wire(value.role);
        let sanitized = matches!(role, MessageRole::Context | MessageRole::Unknown);
        let blocks = value
            .blocks
            .into_iter()
            .filter_map(block_from_wire)
            .filter(|block| {
                if !sanitized {
                    return true;
                }
                matches!(
                    &block.content,
                    Some(content_block::Content::Notice(notice))
                        if matches!(
                            notice.category,
                            NoticeCategory::Context | NoticeCategory::Omission
                        )
                )
            })
            .collect();
        Self {
            message_id: value.message_id,
            role,
            blocks,
            authored_at_unix_ms: value.authored_at_unix_ms,
            delivery_id: (role == MessageRole::User && !value.delivery_id.is_empty())
                .then_some(value.delivery_id),
        }
    }
}

impl From<whalerein_proto::Approval> for Approval {
    fn from(value: whalerein_proto::Approval) -> Self {
        Self {
            approval_id: value.approval_id,
            session_id: value.session_id,
            tool_name: value.tool_name,
            call_id: value.call_id,
            reason: value.reason,
            digest: value.digest,
            version: value.version,
            expires_at_unix_ms: value.expires_at_unix_ms,
            state: ApprovalState::try_from(value.state).unwrap_or_default(),
            decision: ApprovalDecision::try_from(value.decision).unwrap_or_default(),
            instance_id: value.instance_id,
            review_action: value.review_action,
            review_target: value.review_target,
            review_impact: value.review_impact,
            review_availability: review_availability_token(value.review_availability).to_owned(),
        }
    }
}

impl TryFrom<whalerein_proto::SessionState> for SessionState {
    type Error = CoreError;

    /// Project one wire state. An unknown `RunPhase` means the peer speaks a
    /// newer contract: reject it instead of falling back to the zero value and
    /// treating an unknown phase as idle.
    fn try_from(value: whalerein_proto::SessionState) -> CoreResult<Self> {
        let run_phase =
            RunPhase::try_from(value.run_phase).map_err(|_| CoreError::ProtocolIncompatible)?;
        Ok(Self {
            session: value.session.map(Into::into),
            live_epoch: value.live_epoch,
            revision: value.revision as i64,
            history_head: value.history_head,
            projection_id: value.projection_id,
            run_phase,
            // Approvals are content. They arrive only through the bounded
            // ApprovalList query and are merged by the observation that emits
            // this state.
            approvals: Vec::new(),
            approvals_loaded: false,
        })
    }
}

const ATTEMPTS: usize = 8;
const PREVIEW_BYTES: usize = 1024 * 1024;
const TOTAL_BYTES: usize = 8 * PREVIEW_BYTES;
const SETTLED: usize = 4096;
/// Ended committed attempts whose preview is retained briefly so a durable
/// commit that arrives after its end can still reconcile the streamed prefix.
const SETTLED_PREVIEWS: usize = 2;
/// Bound on the delivered committed-message identities kept for reconnect
/// dedupe. It covers a large replayed tail without growing without bound.
const DELIVERED: usize = 16_384;

/// Leading bytes already streamed for a committed message, split by kind so a
/// hidden reasoning prefix never offsets answer rendering.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default)]
pub struct PreviewPrefix {
    pub text_bytes: usize,
    pub reasoning_bytes: usize,
}

/// Actual branch taken while applying one live frame. Boundary observation
/// records the confirmed disposition instead of guessing from a missing view.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum LiveDisposition {
    Applied,
    Duplicate,
    Stale,
}

#[derive(Debug, Clone, PartialEq)]
pub enum ViewUpdate {
    State(SessionState),
    Preview {
        attempt: AttemptRef,
        block_id: String,
        kind: BlockKind,
        text: String,
        replace: bool,
        incomplete: bool,
    },
    Message {
        message: ConversationMessage,
        origin: Option<AttemptRef>,
        preview_prefix: Option<PreviewPrefix>,
    },
    ToolActivity(ToolActivity),
    AttemptEnded {
        attempt: AttemptRef,
        outcome: AttemptOutcome,
    },
    Reset,
}

#[derive(Debug, Clone, PartialEq, Eq)]
struct PreviewBlock {
    block_id: String,
    kind: BlockKind,
    text: String,
}

#[derive(Default)]
struct Attempt {
    last: u64,
    /// Preview text per block, in first-seen order. A block ID has exactly one
    /// checked kind; a later frame cannot change that kind.
    blocks: Vec<PreviewBlock>,
    intact: bool,
    /// The attempt already reported `Ended(Committed)`. Its preview is kept
    /// only for a following origin-linked commit and no longer occupies an
    /// admission slot or accepts frames.
    settled: bool,
}

impl Attempt {
    fn block_mut(&mut self, block_id: &str, kind: BlockKind) -> CoreResult<&mut String> {
        if let Some(index) = self
            .blocks
            .iter()
            .position(|block| block.block_id == block_id)
        {
            if self.blocks[index].kind != kind {
                return Err(CoreError::Security(
                    "live block kind changed for one block identity".into(),
                ));
            }
            return Ok(&mut self.blocks[index].text);
        }
        self.blocks.push(PreviewBlock {
            block_id: block_id.to_owned(),
            kind,
            text: String::new(),
        });
        Ok(&mut self.blocks.last_mut().expect("just pushed").text)
    }

    fn text_len(&self) -> usize {
        self.blocks.iter().map(|block| block.text.len()).sum()
    }

    fn preview_of(&self, block_id: &str, kind: BlockKind) -> Option<&str> {
        self.blocks
            .iter()
            .find(|block| block.block_id == block_id && block.kind == kind)
            .map(|block| block.text.as_str())
    }

    /// Counts the leading run of committed visible blocks that this Attempt
    /// already streamed with the same kind and identity.
    fn preview_prefix(&self, message: &ConversationMessage) -> PreviewPrefix {
        let mut prefix = PreviewPrefix::default();
        for block in &message.blocks {
            let (kind, text) = match &block.content {
                Some(content_block::Content::Text(content)) => (BlockKind::Text, &content.text),
                Some(content_block::Content::Reasoning(content)) => {
                    (BlockKind::Reasoning, &content.text)
                }
                _ => break,
            };
            let Some(preview) = self.preview_of(&block.block_id, kind) else {
                break;
            };
            if !text.starts_with(preview) {
                break;
            }
            match kind {
                BlockKind::Text => prefix.text_bytes += preview.len(),
                BlockKind::Reasoning => prefix.reasoning_bytes += preview.len(),
                BlockKind::Unspecified => {}
            }
        }
        prefix
    }
}

#[derive(Default)]
pub(crate) struct Conversation {
    epoch: String,
    active: HashMap<String, Attempt>,
    completed: VecDeque<(String, Instant)>,
    /// Settled attempt identities that already reported a non-committed
    /// terminal outcome; a repeated failure end is stale.
    failed: HashSet<String>,
    /// Ended committed attempts whose preview is still retained for a commit
    /// that follows its end, oldest first.
    settled_previews: VecDeque<String>,
    tools: ToolActivities,
    pending_activity_updates: Vec<ToolActivity>,
    // Committed message identities already delivered to this viewer. This set
    // survives `reset` so a reconnecting watch or a gap recovery cannot print
    // the same committed message twice, while a cold attach baseline can mark
    // history as seen without emitting it.
    delivered: HashSet<String>,
    delivered_order: VecDeque<String>,
}

impl Conversation {
    /// Reset provisional attempt state for a new live epoch.
    ///
    /// Delivered committed identities are intentionally retained: a reconnect
    /// or a snapshot recovery replaces the transport, not what the viewer has
    /// already seen. Explicit `sync` uses a fresh Conversation and therefore
    /// still reports the whole committed history.
    pub(crate) fn reset(&mut self, epoch: &str) -> ViewUpdate {
        let previous_epoch = std::mem::replace(&mut self.epoch, epoch.into());
        let abandoned: Vec<_> = self.active.keys().cloned().collect();
        for attempt_id in abandoned {
            self.tools.abandon_attempt(&AttemptRef {
                live_epoch: previous_epoch.clone(),
                attempt_id,
            });
        }
        self.active.clear();
        self.completed.clear();
        self.failed.clear();
        self.settled_previews.clear();
        self.pending_activity_updates.clear();
        ViewUpdate::Reset
    }

    /// Mark every active preview as incomplete after a live-class loss. The
    /// next frame for an attempt reports `incomplete`, and the committed
    /// message or an authoritative read repairs the final view.
    pub(crate) fn mark_preview_incomplete(&mut self) {
        for attempt in self.active.values_mut() {
            attempt.intact = false;
        }
    }

    /// Replace every projection-bound view after the Source reports a new
    /// canonical content projection. Unlike a reconnect reset, this discards
    /// delivered identities and settled tool state because they belonged to
    /// the previous namespace.
    pub(crate) fn reset_projection(&mut self, epoch: &str) -> ViewUpdate {
        self.delivered.clear();
        self.delivered_order.clear();
        self.tools = ToolActivities::default();
        self.reset(epoch)
    }

    /// Discard an invalidated committed range while retaining the active
    /// connection's epoch for subsequent live frames.
    pub(crate) fn clear_history_projection(&mut self) {
        let epoch = self.epoch.clone();
        self.reset_projection(&epoch);
    }

    /// Drain tool activity updates produced by committed folds.
    pub(crate) fn take_activity_updates(&mut self) -> Vec<ViewUpdate> {
        self.pending_activity_updates
            .drain(..)
            .map(ViewUpdate::ToolActivity)
            .collect()
    }

    /// Mark a committed message as already visible without emitting it.
    ///
    /// A watch attach replays history to rebuild the local cache; that baseline
    /// is not new output. Later gap recovery can then deliver only messages
    /// that were never observed.
    pub(crate) fn mark_delivered(&mut self, upsert: &MessageUpsert) {
        if let Some(message) = &upsert.message {
            // A cold baseline is not new output, but its committed tool
            // occurrences still belong to the canonical activity view.
            let message: ConversationMessage = message.clone().into();
            self.fold_tools(&message, None, false);
            self.mark_delivered_id(&message.message_id);
        }
    }

    fn fold_tools(
        &mut self,
        message: &ConversationMessage,
        origin: Option<&AttemptRef>,
        emit: bool,
    ) {
        for activity in message.tool_activities() {
            let mut activity = activity;
            if activity.attempt.is_none() {
                activity.attempt = origin.cloned();
            }
            let before = self.tools.get(&activity.id.call_id).cloned();
            let merged = self.tools.merge(activity).clone();
            if emit && before.as_ref() != Some(&merged) {
                self.pending_activity_updates.push(merged);
            }
        }
    }

    /// Mark one committed identity as already visible to this viewer.
    pub(crate) fn mark_delivered_id(&mut self, message_id: &str) {
        if !message_id.is_empty() {
            self.note_delivered(message_id);
        }
    }

    /// Whether one committed identity was already delivered to this viewer,
    /// including a silent cold baseline or a replayed history range.
    pub(crate) fn was_delivered(&self, message_id: &str) -> bool {
        !message_id.is_empty() && self.delivered.contains(message_id)
    }

    fn note_delivered(&mut self, message_id: &str) -> bool {
        if !self.delivered.insert(message_id.to_owned()) {
            return false;
        }
        self.delivered_order.push_back(message_id.to_owned());
        while self.delivered_order.len() > DELIVERED {
            if let Some(evicted) = self.delivered_order.pop_front() {
                self.delivered.remove(&evicted);
            }
        }
        true
    }

    #[cfg(test)]
    pub(crate) fn live(&mut self, frame: &LiveFrame) -> CoreResult<Option<ViewUpdate>> {
        Ok(self.live_decided(frame)?.0)
    }

    /// Apply one live frame and report the actual branch taken. Callers that
    /// own boundary observation need `duplicate`/`stale` separately from an
    /// applied frame that produced no visible update.
    pub(crate) fn live_decided(
        &mut self,
        frame: &LiveFrame,
    ) -> CoreResult<(Option<ViewUpdate>, LiveDisposition)> {
        let reference = frame
            .attempt
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing attempt identity".into()))?;
        if reference.live_epoch.is_empty()
            || reference.attempt_id.is_empty()
            || reference.attempt_id.len() > 512
            || frame.first_seq == 0
            || frame.last_seq < frame.first_seq
            || frame.payload.is_none()
        {
            return Err(CoreError::Security("invalid live frame".into()));
        }
        let block_kind = match frame.payload.as_ref() {
            Some(live_frame::Payload::Delta(delta)) => {
                Some(BlockKind::try_from(delta.kind).map_err(|_| CoreError::ProtocolIncompatible)?)
            }
            Some(live_frame::Payload::Reset(reset)) => {
                Some(BlockKind::try_from(reset.kind).map_err(|_| CoreError::ProtocolIncompatible)?)
            }
            _ => None,
        };
        if let Some(kind) = block_kind {
            if frame.block_id.is_empty() {
                return Err(CoreError::Security("missing text block identity".into()));
            }
            if !matches!(kind, BlockKind::Text | BlockKind::Reasoning) {
                return Err(CoreError::Security("invalid live block kind".into()));
            }
        }
        if self.epoch.is_empty() {
            // A WatchReady state may omit the epoch; adopt the first
            // authenticated live frame instead of discarding every preview.
            self.epoch = reference.live_epoch.clone();
        }
        if reference.live_epoch != self.epoch {
            return Ok((None, LiveDisposition::Stale));
        }
        self.expire();
        // Terminal outcomes settle the attempt without admitting a preview.
        if let Some(live_frame::Payload::Ended(end)) = frame.payload.as_ref() {
            // An unknown outcome means the peer speaks a newer contract; never
            // settle the Attempt by falling back to the zero value. The
            // normalized Core enum folds unknown values to its default, so
            // validate the raw wire value first.
            if whalerein_proto::AttemptOutcome::try_from(end.outcome).is_err() {
                return Err(CoreError::ProtocolIncompatible);
            }
            let outcome = AttemptOutcome::try_from(end.outcome).unwrap_or_default();
            let attempt_id = reference.attempt_id.as_str();
            // A duplicate or out-of-order end for the attempt its preview still
            // tracks is stale. A settled preview retained for late durable
            // reconciliation must not drop a subsequent turn-end failure.
            if self
                .active
                .get(attempt_id)
                .is_some_and(|attempt| !attempt.settled && frame.last_seq <= attempt.last)
            {
                return Ok((None, LiveDisposition::Duplicate));
            }
            let settled = self.completed.iter().any(|(id, _)| id == attempt_id);
            // A committed step can be followed by an authoritative turn-end
            // failure for the same attempt identity. Deliver that one failure;
            // a late preview frame, a duplicate committed end or a repeated
            // failure end for an already-settled attempt stays stale.
            let failure = matches!(
                outcome,
                AttemptOutcome::Abandoned
                    | AttemptOutcome::Interrupted
                    | AttemptOutcome::AttemptFailed
            );
            if settled && !(failure && !self.failed.contains(attempt_id)) {
                return Ok((None, LiveDisposition::Stale));
            }
            match outcome {
                AttemptOutcome::Committed => {
                    // Block late frames now, but retain an in-flight preview
                    // briefly so a durable commit that arrives after its end
                    // can still reconcile the streamed prefix.
                    self.retain_settled_preview(attempt_id);
                    self.note_completed(attempt_id);
                }
                // An unspecified outcome settles the preview but writes no
                // terminal phase; a later authoritative failure may still
                // classify the turn.
                AttemptOutcome::Unspecified => self.settle(attempt_id),
                _ => {
                    self.tools.abandon_attempt(&reference.clone().into());
                    self.settle_failed(attempt_id);
                }
            }
            return Ok((
                Some(ViewUpdate::AttemptEnded {
                    attempt: reference.clone().into(),
                    outcome,
                }),
                LiveDisposition::Applied,
            ));
        }
        if self
            .completed
            .iter()
            .any(|(id, _)| id == &reference.attempt_id)
        {
            return Ok((None, LiveDisposition::Stale));
        }
        let unsettled = self
            .active
            .values()
            .filter(|attempt| !attempt.settled)
            .count();
        if !self.active.contains_key(&reference.attempt_id) && unsettled >= ATTEMPTS {
            return Err(CoreError::Unavailable(
                "preview admission budget exceeded".into(),
            ));
        }
        let total: usize = self
            .active
            .values()
            .filter(|attempt| !attempt.settled)
            .map(Attempt::text_len)
            .sum();
        let attempt = self.active.entry(reference.attempt_id.clone()).or_default();
        if frame.last_seq <= attempt.last {
            return Ok((None, LiveDisposition::Duplicate));
        }
        let contiguous = frame.first_seq == attempt.last + 1;
        let started = matches!(frame.payload, Some(live_frame::Payload::Started(_)));
        if attempt.last == 0 {
            attempt.intact = started && contiguous;
        } else {
            attempt.intact &= contiguous;
        }
        if let Some(kind) = block_kind {
            if attempt
                .blocks
                .iter()
                .any(|block| block.block_id == frame.block_id && block.kind != kind)
            {
                // Reject before consuming the sequence so a corrected frame can
                // still be applied.
                return Err(CoreError::Security(
                    "live block kind changed for one block identity".into(),
                ));
            }
        }
        attempt.last = frame.last_seq;
        match frame.payload.as_ref().expect("validated payload") {
            live_frame::Payload::Started(_) => Ok((None, LiveDisposition::Applied)),
            live_frame::Payload::Delta(delta) => {
                let text = delta.text.as_str();
                let kind = block_kind.expect("validated delta kind");
                let replace = false;
                let current = attempt.block_mut(&frame.block_id, kind)?;
                let replacement = current.len() + text.len();
                let total_after = total - current.len() + replacement;
                if replacement > PREVIEW_BYTES || total_after > TOTAL_BYTES {
                    // A truncated preview cannot be reconciled with its commit.
                    attempt.intact = false;
                } else {
                    current.push_str(text);
                }
                Ok((
                    Some(ViewUpdate::Preview {
                        attempt: reference.clone().into(),
                        block_id: frame.block_id.clone(),
                        kind,
                        text: text.to_owned(),
                        replace,
                        incomplete: !attempt.intact,
                    }),
                    LiveDisposition::Applied,
                ))
            }
            live_frame::Payload::Reset(reset) => {
                let text = reset.text.as_str();
                let kind = block_kind.expect("validated reset kind");
                let replace = true;
                let intact = attempt.intact;
                let current = attempt.block_mut(&frame.block_id, kind)?;
                // Native block settlement can repeat the entire text already
                // delivered in order. Keep its position without repainting it.
                if intact && current == text {
                    return Ok((None, LiveDisposition::Applied));
                }
                let replacement = text.len();
                let total_after = total - current.len() + replacement;
                if replacement > PREVIEW_BYTES || total_after > TOTAL_BYTES {
                    attempt.intact = false;
                } else {
                    // The reset carries the full authoritative content of this
                    // block; it does not invalidate other blocks.
                    *current = text.to_owned();
                }
                Ok((
                    Some(ViewUpdate::Preview {
                        attempt: reference.clone().into(),
                        block_id: frame.block_id.clone(),
                        kind,
                        text: text.to_owned(),
                        replace,
                        incomplete: !attempt.intact,
                    }),
                    LiveDisposition::Applied,
                ))
            }
            live_frame::Payload::Ended(_) => {
                unreachable!("ended frames are handled before preview admission")
            }
        }
    }

    pub(crate) fn committed(&mut self, upsert: &MessageUpsert) -> CoreResult<ViewUpdate> {
        let message = upsert
            .message
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing committed message".into()))?;
        if message.message_id.is_empty()
            || message
                .blocks
                .iter()
                .any(|b| b.block_id.is_empty() || b.content.is_none())
        {
            return Err(CoreError::Security("invalid committed message".into()));
        }
        let origin: Option<AttemptRef> = upsert.origin.clone().map(Into::into);
        let message: ConversationMessage = message.clone().into();
        let mut prefix = None;
        if let Some(origin) = &origin {
            if origin.live_epoch == self.epoch {
                if let Some(attempt) = self.active.get(&origin.attempt_id) {
                    if attempt.intact {
                        prefix = Some(attempt.preview_prefix(&message));
                    }
                }
                self.settle(&origin.attempt_id);
            }
        }
        self.fold_tools(&message, origin.as_ref(), true);
        Ok(ViewUpdate::Message {
            message,
            origin,
            preview_prefix: prefix,
        })
    }

    /// Format one committed message that this viewer has not seen before.
    ///
    /// Returns `None` for a duplicate identity (a replayed batch, a reconnect
    /// snapshot that overlaps live output, or a gap snapshot that repeats
    /// already printed history), so each committed message is emitted exactly
    /// once per watch.
    pub(crate) fn committed_once(
        &mut self,
        upsert: &MessageUpsert,
    ) -> CoreResult<Option<ViewUpdate>> {
        let message = upsert
            .message
            .as_ref()
            .ok_or_else(|| CoreError::Security("missing committed message".into()))?;
        let message_id = message.message_id.clone();
        let update = self.committed(upsert)?;
        if !self.note_delivered(&message_id) {
            return Ok(None);
        }
        Ok(Some(update))
    }

    fn settle(&mut self, id: &str) {
        self.active.remove(id);
        self.settled_previews.retain(|known| known != id);
        self.note_completed(id);
    }
    /// Record a non-committed terminal outcome. A subsequent duplicate failure
    /// end for the same attempt is stale.
    fn settle_failed(&mut self, id: &str) {
        self.active.remove(id);
        self.settled_previews.retain(|known| known != id);
        self.failed.insert(id.to_owned());
        self.note_completed(id);
    }
    /// Mark one attempt as settled, retaining its preview (bounded) until a
    /// following origin-linked commit consumes the prefix.
    fn retain_settled_preview(&mut self, id: &str) {
        let Some(attempt) = self.active.get_mut(id) else {
            return;
        };
        attempt.settled = true;
        if !self.settled_previews.iter().any(|known| known == id) {
            self.settled_previews.push_back(id.to_owned());
        }
        while self.settled_previews.len() > SETTLED_PREVIEWS {
            if let Some(evicted) = self.settled_previews.pop_front() {
                self.active.remove(&evicted);
            }
        }
    }
    fn note_completed(&mut self, id: &str) {
        if !self.completed.iter().any(|(known, _)| known == id) {
            self.completed.push_back((id.into(), Instant::now()));
        }
        while self.completed.len() > SETTLED {
            if let Some((evicted, _)) = self.completed.pop_front() {
                self.failed.remove(&evicted);
                self.settled_previews.retain(|known| known != &evicted);
                self.active.remove(&evicted);
            }
        }
    }
    fn expire(&mut self) {
        while self
            .completed
            .front()
            .is_some_and(|(_, at)| at.elapsed() > Duration::from_secs(60))
        {
            if let Some((evicted, _)) = self.completed.pop_front() {
                self.failed.remove(&evicted);
                self.settled_previews.retain(|known| known != &evicted);
                self.active.remove(&evicted);
            }
        }
    }
}

/// Answer and notice text of a committed message. Reasoning, tool activity and
/// attachment content are deliberately excluded.
pub fn message_text(message: &ConversationMessage) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match &block.content {
            Some(content_block::Content::Text(text)) => Some(text.text.as_str()),
            Some(content_block::Content::Notice(notice)) => notice.summary.as_deref(),
            _ => None,
        })
        .collect()
}

/// Reasoning text of a committed message, in committed order.
pub fn reasoning_text(message: &ConversationMessage) -> String {
    message
        .blocks
        .iter()
        .filter_map(|block| match &block.content {
            Some(content_block::Content::Reasoning(reasoning)) => Some(reasoning.text.as_str()),
            _ => None,
        })
        .collect()
}

impl From<whalerein_proto::ToolActivity> for ToolActivity {
    fn from(value: whalerein_proto::ToolActivity) -> Self {
        tool_activity_from_wire(value).unwrap_or_else(|| ToolActivity {
            id: ToolActivityId::default(),
            name: String::new(),
            summary: None,
            order: 0,
            state: ToolState::Unknown,
            stages: Vec::new(),
            progress: None,
            failure_code: None,
            result: Vec::new(),
            outcome: ToolOutcome::Unspecified,
            attempt: None,
            call_missing: true,
            questions: Vec::new(),
        })
    }
}

#[cfg(test)]
mod tests;
