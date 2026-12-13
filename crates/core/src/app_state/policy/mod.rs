//! Cross-platform business policies.
//!
//! These decisions used to be duplicated in Swift and Kotlin. They now live in
//! one place so a rule change cannot drift between platforms.

use crate::api::SessionCapabilities;
use crate::app_state::error::{AppError, AppResult, ErrorCode};

use crate::app_state::snapshot::{
    AppDeliveryChoice, BlockPayload, ComposerCapabilities, DeliverySelection,
};

// ---------------------------------------------------------------------------
// Delivery policy
// ---------------------------------------------------------------------------

/// Capability booleans derived from one source advertisement, with a
/// deliberate fallback for peers that predate capability reporting.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) struct CapabilityProjection {
    pub supports_queue: bool,
    pub supports_start_if_idle: bool,
    pub supports_steer: bool,
    pub interrupt: bool,
    pub approvals: bool,
    pub queue_read: bool,
    pub queue_edit: bool,
    pub queue_remove: bool,
    pub queue_promote: bool,
    pub history_page: bool,
    pub fork: bool,
    pub model_selection: bool,
    pub questions_read: bool,
    pub questions_answer: bool,
    pub attachments: bool,
    pub live_text: bool,
    pub live_reasoning: bool,
    pub tool_activity: bool,
}

impl CapabilityProjection {
    /// Project one source capability report. A running source can still queue,
    /// but `start_if_idle` is only offered while it is actually idle.
    pub fn from_session(capabilities: Option<&SessionCapabilities>) -> Self {
        let Some(capabilities) = capabilities else {
            // A peer without a capability report still accepts the native
            // queue and start-if-idle send; steering must be advertised.
            return Self {
                supports_queue: true,
                supports_start_if_idle: true,
                supports_steer: false,
                interrupt: true,
                approvals: true,
                queue_read: false,
                queue_edit: false,
                queue_remove: false,
                queue_promote: false,
                history_page: true,
                fork: false,
                model_selection: false,
                questions_read: false,
                questions_answer: false,
                attachments: true,
                live_text: true,
                live_reasoning: true,
                tool_activity: true,
            };
        };
        let has = |mode: &str| {
            capabilities
                .delivery_modes
                .iter()
                .any(|value| value.eq_ignore_ascii_case(mode))
        };
        Self {
            supports_queue: has("ENQUEUE_AFTER_RUN") || has("QUEUE"),
            supports_start_if_idle: has("START_IF_IDLE"),
            supports_steer: has("STEER"),
            interrupt: capabilities.interrupt,
            approvals: capabilities.approvals,
            queue_read: capabilities.pending_queue_read,
            queue_edit: capabilities.pending_queue_edit,
            queue_remove: capabilities.pending_queue_remove,
            queue_promote: capabilities.pending_queue_steer,
            history_page: capabilities.history_page,
            fork: capabilities.session_fork,
            model_selection: capabilities.model_selection,
            questions_read: capabilities.questions_read,
            questions_answer: capabilities.questions_answer_open
                || capabilities.questions_answer_continued,
            attachments: capabilities.attachments,
            live_text: capabilities.live_text,
            live_reasoning: capabilities.live_reasoning,
            tool_activity: capabilities.tool_activity,
        }
    }

    /// Delivery choices this source offers right now.
    pub fn delivery_choices(self, running: bool) -> Vec<AppDeliveryChoice> {
        delivery_choices_for(
            self.supports_queue,
            self.supports_start_if_idle,
            self.supports_steer,
            running,
        )
    }

    /// Project the flat composer controls a shell renders.
    pub fn composer(self, running: bool) -> ComposerCapabilities {
        let choices = self.delivery_choices(running);
        ComposerCapabilities {
            can_send: !choices.is_empty(),
            can_interrupt: self.interrupt && running,
            interrupting: false,
            can_reconnect: false,
            can_approve: self.approvals,
            can_answer_questions: self.questions_read && self.questions_answer,
            can_read_queue: self.queue_read,
            can_edit_queue: self.queue_edit,
            can_remove_queue: self.queue_remove,
            can_promote_queue: self.queue_promote,
            can_fork: self.fork,
            can_select_model: self.model_selection,
            attachments: self.attachments,
            live_text: self.live_text,
            live_reasoning: self.live_reasoning,
            tool_activity: self.tool_activity,
        }
    }

    /// Delivery choices plus the current selection. A previously selected mode
    /// that the source no longer offers falls back to the new default.
    pub fn delivery_selection(
        self,
        running: bool,
        selected: Option<AppDeliveryChoice>,
    ) -> DeliverySelection {
        let choices = self.delivery_choices(running);
        let default_choice = choices.first().copied();
        let selected = selected
            .filter(|choice| choices.contains(choice))
            .or(default_choice);
        DeliverySelection {
            choices,
            default_choice,
            selected,
        }
    }
}

/// The one delivery rule both the projection and the exported helper read.
fn delivery_choices_for(
    supports_queue: bool,
    supports_start_if_idle: bool,
    supports_steer: bool,
    running: bool,
) -> Vec<AppDeliveryChoice> {
    let mut choices = Vec::new();
    if supports_queue {
        choices.push(AppDeliveryChoice::Queue);
    }
    // Start-if-idle is meaningless while a turn is already running.
    if supports_start_if_idle && !running {
        choices.push(AppDeliveryChoice::Send);
    }
    if supports_steer {
        choices.push(AppDeliveryChoice::Steer);
    }
    choices
}

/// Delivery modes a source advertises, in composer order. Exported so shells
/// never re-derive the capability rule (queue, start-if-idle, steer).
pub fn delivery_modes(
    supports_queue: bool,
    supports_start_if_idle: bool,
    supports_steer: bool,
    running: bool,
) -> Vec<&'static str> {
    delivery_choices_for(
        supports_queue,
        supports_start_if_idle,
        supports_steer,
        running,
    )
    .into_iter()
    .map(|choice| match choice {
        AppDeliveryChoice::Queue => "queue",
        AppDeliveryChoice::Send => "send",
        AppDeliveryChoice::Steer => "steer",
    })
    .collect()
}

/// Validate one requested delivery mode against the live capabilities.
pub(crate) fn resolve_delivery(
    requested: AppDeliveryChoice,
    capabilities: Option<&SessionCapabilities>,
    running: bool,
) -> AppResult<AppDeliveryChoice> {
    let projection = CapabilityProjection::from_session(capabilities);
    if projection.delivery_choices(running).contains(&requested) {
        Ok(requested)
    } else {
        Err(AppError::new(ErrorCode::Unsupported))
    }
}

mod model;
mod session_list;
#[cfg(test)]
mod tests;

#[cfg(test)]
pub(crate) use model::MAX_INVITATION_BYTES;
pub use model::{
    catalog_fingerprint, operation_status_name, pairing_prompt_expiry, resolved_effort_id,
    resolved_effort_name, validate_invitation, validate_pairing_fingerprint,
    PAIRING_DECISION_TIMEOUT_MS, PAIRING_PROMPT_TIMEOUT_MS,
};
pub(crate) use model::{catalog_view, effective_model_view, is_choice_contained, picker_view};
pub(crate) use session_list::session_status;
pub(crate) use session_list::{project_session_list, suggested_create_cwd};

// ---------------------------------------------------------------------------
// Conversation block mapping helpers
// ---------------------------------------------------------------------------

/// Map one committed Core block payload into the display projection.
pub(crate) fn committed_block_payload(
    content: Option<&crate::conversation::content_block::Content>,
) -> Option<BlockPayload> {
    use crate::conversation::content_block::Content;
    Some(match content? {
        Content::Text(text) => BlockPayload::Text {
            text: text.text.clone(),
        },
        Content::Reasoning(reasoning) => BlockPayload::Reasoning {
            text: reasoning.text.clone(),
        },
        Content::ToolActivity(activity) => BlockPayload::Tool {
            call_id: activity.id.call_id.clone(),
            name: activity.name.clone(),
            summary: activity.summary.clone(),
            state: tool_state(activity),
            progress: activity.progress.clone(),
            failure_code: activity.failure_code.clone(),
        },
        Content::Notice(notice) => BlockPayload::Notice {
            category: notice.category.as_str_name().to_owned(),
            state: notice.state.as_str_name().to_owned(),
            summary: notice.summary.clone(),
        },
        Content::Attachment(attachment) => BlockPayload::Attachment {
            media_type: attachment.media_type.clone(),
            name: attachment.name.clone(),
            size: attachment.size,
            available: attachment.available,
            reference: attachment.attachment_ref.clone(),
        },
    })
}

pub(crate) fn tool_state(activity: &crate::conversation::ToolActivity) -> ToolRunState {
    use crate::conversation::ToolState;
    match activity.state {
        ToolState::Preparing => ToolRunState::Preparing,
        ToolState::Running => ToolRunState::Running,
        ToolState::Succeeded => ToolRunState::Succeeded,
        ToolState::Failed => ToolRunState::Failed,
        ToolState::Interrupted => ToolRunState::Interrupted,
        ToolState::Abandoned => ToolRunState::Abandoned,
        ToolState::Unknown => ToolRunState::Unknown,
    }
}

use crate::app_state::snapshot::ToolRunState;
