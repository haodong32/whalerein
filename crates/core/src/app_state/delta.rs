//! High-frequency deltas pushed beside the structural snapshots.
//!
//! Token output never retransmits the whole timeline. A delta names exactly one
//! `attempt_id`/`block_id` (or one attachment) so a shell can patch its view in
//! place.

use serde::{Deserialize, Serialize};

use crate::app_state::snapshot::{
    AppCommandStatus, AppQuestionFreshness, AppQuestionsView, ApprovalItem, QueueView, SessionRef,
    TimelineItem, ToolRunState, TransferState,
};

/// One streaming or structural delta.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(tag = "kind", rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum LiveDelta {
    /// Answer text for one preview block.
    TextDelta {
        session: SessionRef,
        attempt_id: String,
        block_id: String,
        /// Increment to append, or the full block when `replace` is true.
        chunk: String,
        replace: bool,
        /// The block lost a frame; the committed message repairs it.
        incomplete: bool,
    },
    /// Reasoning text for one preview block.
    ReasoningDelta {
        session: SessionRef,
        attempt_id: String,
        block_id: String,
        chunk: String,
        replace: bool,
        incomplete: bool,
    },
    /// One live tool activity update.
    ToolDelta {
        session: SessionRef,
        attempt_id: Option<String>,
        call_id: String,
        name: String,
        summary: Option<String>,
        state: ToolRunState,
        progress: Option<String>,
        failure_code: Option<String>,
    },
    /// One preview block reached its authoritative content.
    BlockFinished {
        session: SessionRef,
        attempt_id: String,
        block_id: String,
    },
    /// One live attempt ended.
    AttemptEnded {
        session: SessionRef,
        attempt_id: String,
        /// Stable attempt outcome label (`COMMITTED`, `ABANDONED`, ...).
        outcome: String,
        committed: bool,
    },
    /// One committed message was merged into the timeline.
    MessageCommitted {
        session: SessionRef,
        item: TimelineItem,
    },
    /// The most recent command settled.
    CommandSettled {
        session: SessionRef,
        status: AppCommandStatus,
        command_id: Option<String>,
        message_id: Option<String>,
    },
    /// The pending approval list changed.
    ApprovalsChanged {
        session: SessionRef,
        approvals: Vec<ApprovalItem>,
    },
    /// The question facet changed.
    QuestionsChanged {
        session: SessionRef,
        freshness: AppQuestionFreshness,
        batches: u32,
        questions: AppQuestionsView,
    },
    /// The source queue changed.
    QueueChanged {
        session: SessionRef,
        queue: QueueView,
    },
    /// One attachment transfer advanced.
    TransferProgress {
        session: SessionRef,
        attachment_ref: String,
        received: u64,
        total: u64,
        state: TransferState,
    },
    /// Core cleared the active live preview (committed assistant reply, attempt
    /// ended, disconnect, reset, or session close). Shells simply clear their
    /// live accumulator without re-deriving clear rules.
    PreviewCleared { session: SessionRef },
    /// A lifecycle notice a shell may surface without message content.
    Notice {
        session: Option<SessionRef>,
        code: String,
    },
}
