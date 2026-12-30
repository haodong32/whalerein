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
        running_preference: AppDeliveryChoice,
    ) -> DeliverySelection {
        let choices = self.delivery_choices(running);
        let default_choice = choices.first().copied();
        let selected = selected
            .filter(|choice| choices.contains(choice))
            .or(default_choice);
        // The running rule is projected from the modes the source offers while
        // a turn is in progress, and the idle rule from the idle modes, so the
        // projection states what a submission would use in each state even
        // while the conversation is currently in the other one.
        let running_choices = self.delivery_choices(true);
        let idle_choices = self.delivery_choices(false);
        DeliverySelection {
            choices,
            default_choice,
            selected,
            running: Some(effective_running_delivery(
                running_preference,
                &running_choices,
            )),
            idle: Some(effective_idle_delivery(&idle_choices)),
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

/// Mode a new submission uses while the Agent is running.
///
/// The instance's configured running preference wins when the source
/// advertises it; otherwise the source's projected default (its first
/// advertised mode), and finally the native queue. Both the conversation
/// projection and `ResendMessage` read this one rule.
pub(crate) fn effective_running_delivery(
    preference: AppDeliveryChoice,
    choices: &[AppDeliveryChoice],
) -> AppDeliveryChoice {
    if choices.contains(&preference) {
        preference
    } else {
        choices.first().copied().unwrap_or(AppDeliveryChoice::Queue)
    }
}

/// Mode a new submission uses while the Agent is idle.
///
/// Start-if-idle wins when the source advertises it; otherwise the source's
/// projected default, and finally the native queue.
pub(crate) fn effective_idle_delivery(choices: &[AppDeliveryChoice]) -> AppDeliveryChoice {
    if choices.contains(&AppDeliveryChoice::Send) {
        AppDeliveryChoice::Send
    } else {
        choices.first().copied().unwrap_or(AppDeliveryChoice::Queue)
    }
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
    catalog_fingerprint, operation_status_name, pairing_prompt_expiry, parse_invitation,
    resolved_effort_id, resolved_effort_name, validate_invitation, validate_pairing_fingerprint,
    PAIRING_DECISION_TIMEOUT_MS, PAIRING_PROMPT_TIMEOUT_MS,
};
pub(crate) use model::{catalog_view, effective_model_view, is_choice_contained, picker_view};
pub(crate) use session_list::{
    agent_is_enabled, display_name, project_agent_chips, project_project_sections,
    project_recent_workspaces, project_workspace_summaries, resolve_create_seed,
    select_next_attention_session, session_connection_presentation, session_list_empty_reason,
    session_status, sort_session_rows, suggested_create_cwd,
};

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
        Content::Reasoning(reasoning) => {
            if reasoning.text.trim().is_empty() {
                return None;
            }
            BlockPayload::Reasoning {
                text: reasoning.text.clone(),
            }
        }
        Content::ToolActivity(activity) => {
            let output_parts: Vec<&str> = activity
                .result
                .iter()
                .filter_map(|part| match part {
                    crate::conversation::ToolResultPart::Text(text) if !text.trim().is_empty() => {
                        Some(text.as_str())
                    }
                    _ => None,
                })
                .collect();
            let raw_output = if output_parts.is_empty() {
                None
            } else {
                Some(output_parts.join("\n"))
            };
            let bounded_output = raw_output.as_deref().map(bounded_tool_output);
            let mut questions: Vec<crate::app_state::snapshot::ToolQuestion> = activity
                .questions
                .iter()
                .map(|q| crate::app_state::snapshot::ToolQuestion {
                    id: q.id.clone(),
                    question: q.question.clone(),
                    header: q.header.clone(),
                    options: q.options.clone(),
                    selected: Vec::new(),
                    custom: None,
                    multi_select: q.multi_select,
                })
                .collect();
            // Tool-result images and files keep their own ordered slot inside
            // the tool projection. They are process evidence, not transcript
            // content, so the shell folds them under the tool row.
            let attachments: Vec<crate::app_state::snapshot::ToolAttachment> = activity
                .result
                .iter()
                .filter_map(|part| match part {
                    crate::conversation::ToolResultPart::Attachment(attachment) => {
                        Some(tool_attachment(attachment))
                    }
                    crate::conversation::ToolResultPart::Text(_) => None,
                })
                .collect();
            // Only ask-tool results carry the structured answers envelope. A
            // result row may have a generic `Tool` name, so coalescing supplies
            // the prompt block's question context when it merges the result.
            let is_question =
                !activity.questions.is_empty() || is_question_tool_name(&activity.name);
            let parsed_answers = raw_output
                .as_deref()
                .and_then(parse_question_answers_output);
            let plain_summary =
                || normalize_tool_summary(activity.summary.as_deref(), &activity.name);
            let (summary, output) = if is_question {
                if let Some((formatted_summary, formatted_output, answers)) = parsed_answers {
                    if questions.is_empty() {
                        questions = answers
                            .into_iter()
                            .map(|a| crate::app_state::snapshot::ToolQuestion {
                                id: a.id,
                                question: String::new(),
                                header: None,
                                options: Vec::new(),
                                selected: a.selected,
                                custom: a.custom,
                                multi_select: false,
                            })
                            .collect();
                    } else {
                        merge_question_answers(&mut questions, &answers);
                    }
                    let summary =
                        normalize_tool_summary(activity.summary.as_deref(), &activity.name)
                            .or(formatted_summary);
                    (summary, formatted_output)
                } else {
                    (plain_summary(), bounded_output)
                }
            } else if parsed_answers.is_some()
                && (activity.name.trim().is_empty() || activity.name == "Tool")
            {
                // A generic `Tool` result row may carry the answer envelope for
                // a prompt block elsewhere in the page. Preserve the complete
                // envelope for coalescing; an unused row is bounded after merge.
                (plain_summary(), raw_output)
            } else {
                (plain_summary(), bounded_output)
            };
            BlockPayload::Tool {
                call_id: activity.id.call_id.clone(),
                name: activity.name.clone(),
                summary,
                state: tool_state(activity),
                progress: activity.progress.clone(),
                failure_code: activity.failure_code.clone(),
                output,
                questions,
                attachments,
            }
        }
        Content::Notice(notice) => BlockPayload::Notice {
            category: notice.category.as_str_name().to_owned(),
            state: notice.state.as_str_name().to_owned(),
            summary: notice.summary.clone(),
            count: None,
        },
        Content::Attachment(attachment) => BlockPayload::Attachment {
            media_type: attachment.media_type.clone(),
            name: attachment.name.clone(),
            size: attachment.size,
            available: attachment.available,
            reference: attachment.attachment_ref.clone(),
            cache_key: attachment.cache_key.clone(),
            width: attachment.width,
            height: attachment.height,
            // Hydrated by the controller from Core's verified local cache.
            local_path: None,
        },
    })
}

/// Map one tool-result attachment into the display projection.
fn tool_attachment(
    attachment: &crate::conversation::content_block::AttachmentContent,
) -> crate::app_state::snapshot::ToolAttachment {
    crate::app_state::snapshot::ToolAttachment {
        media_type: attachment.media_type.clone(),
        name: attachment.name.clone(),
        size: attachment.size,
        available: attachment.available,
        reference: attachment.attachment_ref.clone(),
        cache_key: attachment.cache_key.clone(),
        width: attachment.width,
        height: attachment.height,
        local_path: None,
    }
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

pub(crate) fn is_generic_tool_summary(summary: &str, name: &str) -> bool {
    let trimmed = summary.trim();
    if trimmed.is_empty() || trimmed.eq_ignore_ascii_case(name.trim()) {
        return true;
    }
    matches!(
        trimmed.to_ascii_lowercase().as_str(),
        "tool" | "tool completed" | "tool failed" | "tool interrupted" | "tool abandoned"
    )
}

/// Sanitize a tool summary across timeline blocks, preview tools, and live
/// deltas so empty or generic placeholder summaries never leak to the UI.
pub(crate) fn normalize_tool_summary(summary: Option<&str>, name: &str) -> Option<String> {
    let raw = summary?;
    let trimmed = raw.trim();
    if is_generic_tool_summary(trimmed, name) {
        return None;
    }
    let line = trimmed
        .lines()
        .map(str::trim)
        .find(|line| !line.is_empty())?;
    if is_generic_tool_summary(line, name) {
        return None;
    }
    Some(line.to_owned())
}

fn is_question_tool_name(name: &str) -> bool {
    // Exact known ask-tool names only. Real question calls also carry prompt
    // context in `activity.questions`, which is checked separately.
    matches!(
        name.trim().to_ascii_lowercase().as_str(),
        "ask_user_question" | "question" | "user_question"
    )
}

/// Bound raw tool output for display; question-answer payloads are parsed from
/// the complete text before this cap is applied.
pub(crate) fn bounded_tool_output(joined: &str) -> String {
    const MAX_TOOL_OUTPUT_BYTES: usize = 16 * 1024;
    if joined.len() > MAX_TOOL_OUTPUT_BYTES {
        let mut end = MAX_TOOL_OUTPUT_BYTES;
        while end > 0 && !joined.is_char_boundary(end) {
            end -= 1;
        }
        format!("{}…", &joined[..end])
    } else {
        joined.to_owned()
    }
}

#[derive(serde::Deserialize)]
struct QuestionAnswersPayload {
    answers: Vec<QuestionAnswerEntry>,
}

#[derive(serde::Deserialize)]
pub(crate) struct QuestionAnswerEntry {
    #[serde(default)]
    pub(crate) id: String,
    #[serde(default)]
    pub(crate) selected: Vec<String>,
    #[serde(default)]
    pub(crate) custom: Option<String>,
}

pub(crate) fn merge_question_answers(
    prompts: &mut [crate::app_state::snapshot::ToolQuestion],
    answers: &[QuestionAnswerEntry],
) {
    for prompt in prompts.iter_mut() {
        if let Some(answer) = answers
            .iter()
            .find(|a| !a.id.is_empty() && a.id == prompt.id)
        {
            prompt.selected = answer.selected.clone();
            prompt.custom = answer.custom.clone();
        }
    }
}

pub(crate) fn merge_tool_questions(
    target: &mut [crate::app_state::snapshot::ToolQuestion],
    settled: &[crate::app_state::snapshot::ToolQuestion],
) {
    if target.is_empty() {
        return;
    }
    for prompt in target.iter_mut() {
        if let Some(answer) = settled
            .iter()
            .find(|a| !a.id.is_empty() && a.id == prompt.id)
        {
            if prompt.selected.is_empty() && !answer.selected.is_empty() {
                prompt.selected = answer.selected.clone();
            }
            if prompt.custom.is_none() && answer.custom.is_some() {
                prompt.custom = answer.custom.clone();
            }
        }
    }
}

/// Format structured `ask_user_question` JSON results (`{"answers":[...]}`)
/// into a concise inline summary (omitting internal question IDs and skipped
/// entries) plus optional expanded detail and parsed answer records.
#[cfg(test)]
pub(crate) fn format_question_answers_output(
    raw: &str,
) -> Option<(Option<String>, Option<String>)> {
    let (summary, detail, _) = parse_question_answers_output(raw)?;
    Some((summary, detail))
}

pub(crate) fn parse_question_answers_output(
    raw: &str,
) -> Option<(Option<String>, Option<String>, Vec<QuestionAnswerEntry>)> {
    let trimmed = raw.trim();
    if !trimmed.starts_with('{') {
        return None;
    }
    let payload: QuestionAnswersPayload = serde_json::from_str(trimmed).ok()?;
    if payload.answers.is_empty() {
        return None;
    }
    let mut chosen: Vec<String> = Vec::new();
    for entry in &payload.answers {
        let mut values: Vec<&str> = entry
            .selected
            .iter()
            .map(String::as_str)
            .map(str::trim)
            .filter(|s| !s.is_empty())
            .collect();
        if let Some(custom) = entry
            .custom
            .as_deref()
            .map(str::trim)
            .filter(|s| !s.is_empty())
        {
            values.push(custom);
        }
        if !values.is_empty() {
            chosen.push(values.join(", "));
        }
    }
    if chosen.is_empty() {
        return Some((None, None, payload.answers));
    }
    let summary = chosen.join(" · ");
    let needs_detail = chosen.len() > 1 || summary.chars().count() > 40 || summary.contains('\n');
    let detail = if needs_detail {
        Some(chosen.join("\n"))
    } else {
        None
    };
    Some((Some(summary), detail, payload.answers))
}

use crate::app_state::snapshot::ToolRunState;
