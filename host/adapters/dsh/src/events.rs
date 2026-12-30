//! Normalization of DSH durable events and live assistant frames.
//!
//! DSH stays authoritative for its sessions and questions. This module only
//! projects native records into the Host vocabulary; it never invents a
//! message, an answer or a live position the source did not report.

use serde_json::Value;

use whalerein_hub::HistoryMessage;

use crate::protocol::WireSessionEvent;

#[derive(Default)]
struct RetryRecord {
    turn: Option<u64>,
    step: Option<u64>,
}

/// Stateful projection for retries, which need a cancellation notice when a
/// step or turn ends before the scheduled retry starts.
#[derive(Default)]
pub struct Projection {
    retries: std::collections::HashMap<String, RetryRecord>,
}

impl Projection {
    /// Advance retry state from an earlier durable event without emitting
    /// messages, so paged history projections match a continuous live watcher.
    pub fn observe(&mut self, event: &WireSessionEvent) {
        let _ = self.advance_retries(event);
    }

    pub fn messages(&mut self, event: &WireSessionEvent) -> Vec<HistoryMessage> {
        let mut out = project_one(event).into_iter().collect::<Vec<_>>();
        for id in self.advance_retries(event) {
            out.push(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                // One settlement can cancel more than one scheduled retry;
                // the retry id keeps each cancellation notice distinct.
                message_id: format!("notice-retry-cancelled-{}-{}", event.seq, id),
                role: "notice".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Notice(
                    whalerein_hub::NoticeContent {
                        category: whalerein_hub::NoticeCategory::Retry,
                        state: whalerein_hub::NoticeState::Cancelled,
                        summary: Some("Model request retry cancelled".into()),
                    },
                )],
                text: String::new(),
            });
        }
        out
    }

    fn advance_retries(&mut self, event: &WireSessionEvent) -> Vec<String> {
        match event.kind.as_str() {
            "llm/retry" => {
                if let Some(id) = event.data.get("retryId").and_then(Value::as_str) {
                    self.retries.insert(
                        id.to_string(),
                        RetryRecord {
                            turn: event.data.get("turn").and_then(Value::as_u64),
                            step: event.data.get("step").and_then(Value::as_u64),
                        },
                    );
                }
                Vec::new()
            }
            "llm/retry-started" => {
                if let Some(id) = event.data.get("retryId").and_then(Value::as_str) {
                    self.retries.remove(id);
                }
                Vec::new()
            }
            "step/end" | "turn/end" => {
                let turn = event.data.get("turn").and_then(Value::as_u64);
                let step = event.data.get("step").and_then(Value::as_u64);
                let mut cancelled: Vec<String> = self
                    .retries
                    .iter()
                    .filter(|(_, retry)| retry.turn == turn)
                    .filter(|(_, retry)| event.kind == "turn/end" || retry.step == step)
                    .map(|(id, _)| id.clone())
                    .collect();
                // A reverse page can resume within one settlement event.
                cancelled.sort_unstable();
                for id in &cancelled {
                    self.retries.remove(id);
                }
                cancelled
            }
            _ => Vec::new(),
        }
    }
}

/// JSON `null` for an optional error member means "no error"; only a real
/// value is a native failure.
fn native_error_present(data: &Value) -> bool {
    data.get("error").is_some_and(|error| !error.is_null())
}

pub(crate) fn is_retry_lifecycle_event(event: &WireSessionEvent) -> bool {
    matches!(
        event.kind.as_str(),
        "llm/retry" | "llm/retry-started" | "step/end" | "turn/end"
    )
}

/// `interrupted` marks a cancelled assistant message; JSON `null` is absence.
pub(crate) fn assistant_message_interrupted(data: &Value) -> bool {
    data.get("interrupted")
        .is_some_and(|marker| !marker.is_null())
}

/// Whether a durable turn boundary (`turn/end` or the legacy
/// `session/interrupted` event) proves a completed turn.
///
/// DSH's `turn/end.data.reason.kind` is the authoritative turn outcome. Only
/// `completed` and `max-tokens` finish a turn successfully: `max-tokens` is a
/// committed answer truncated at the output-token ceiling, which the history
/// projection already surfaces as a `MaxOutput` notice. `error`, `aborted`,
/// `interrupted` (crash-orphan closer), `blocked` (pre-step rejection),
/// `forked` (fork-boundary closer), a plugin-extended reason and an absent
/// reason are not a completed turn and must not claim completion.
pub(crate) fn turn_end_committed(data: &Value) -> bool {
    matches!(
        data.get("reason")
            .and_then(|reason| reason.get("kind"))
            .and_then(Value::as_str),
        Some("completed" | "max-tokens")
    )
}

/// Settlement recorded by a native `assistant-stream` `end` frame.
///
/// The frame proves only that one LLM attempt settled, not that its turn
/// succeeded. DSH may retry a failed attempt inside the same turn and reports
/// the turn outcome separately in `turn/end`.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) enum AttemptEnd {
    /// Durable `assistant/message` settlement. The durable event, not this
    /// frame, says whether the message was interrupted.
    Message { seq: Option<i64> },
    /// Durable `assistant/attempt` settlement for a failed/aborted attempt.
    Attempt,
    /// No durable settlement could be committed (`abandoned`).
    Abandoned,
    /// Missing or unrecognized outcome.
    Unknown,
}

/// Classify a native `assistant-stream` `end` frame.
pub(crate) fn attempt_end(frame: &Value) -> Option<AttemptEnd> {
    if frame.get("type").and_then(Value::as_str) != Some("end") {
        return None;
    }
    frame
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|attempt| !attempt.is_empty())?;
    let outcome = frame.get("outcome");
    Some(
        match outcome
            .and_then(|value| value.get("kind"))
            .and_then(Value::as_str)
        {
            Some("committed") => {
                let seq = outcome
                    .and_then(|value| value.get("seq"))
                    .and_then(Value::as_i64);
                match outcome
                    .and_then(|value| value.get("eventType"))
                    .and_then(Value::as_str)
                {
                    Some("assistant/message") => AttemptEnd::Message { seq },
                    Some("assistant/attempt") => AttemptEnd::Attempt,
                    _ => AttemptEnd::Unknown,
                }
            }
            Some("abandoned") => AttemptEnd::Abandoned,
            _ => AttemptEnd::Unknown,
        },
    )
}
/// Project one durable Session event with no cross-event retry state.
#[cfg(test)]
pub fn message_from_event(event: &WireSessionEvent) -> Option<HistoryMessage> {
    Projection::default().messages(event).into_iter().next()
}

/// Fixed safe labels for non-human `user/message` events that represent
/// user-facing conversation milestones. All other declared `source.kind`
/// values are model-internal context injections (instructions, catalogs,
/// snapshots, reminders, plugin context) and are dropped silently.
fn user_facing_context_label(source_kind: &str) -> Option<&'static str> {
    Some(match source_kind {
        "agent-message" => "Agent context updated",
        "subagent-settled" => "Subagent context updated",
        "plan-mode" => "Plan mode context updated",
        "schedule" => "Schedule context updated",
        "compact-checkpoint" => "Compaction checkpoint updated",
        "team-message" => "Team context updated",
        "goal" => "Goal context updated",
        "session-reference" => "Session reference context updated",
        "webhook" => "Webhook context updated",
        _ => return None,
    })
}

/// Extract one normalized message from a durable Session event.
pub(crate) fn project_one(event: &WireSessionEvent) -> Option<HistoryMessage> {
    let data = &event.data;
    match event.kind.as_str() {
        "user/message" => {
            let source_kind = data
                .get("source")
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                .filter(|kind| !kind.is_empty());
            match source_kind {
                Some("user") => {}
                Some(kind) => {
                    // Model-visible context injections are never authored by
                    // the human. Project only explicit user-facing milestones
                    // with a fixed safe label; drop internal/plugin context
                    // injections silently so unknown DSH producers never emit
                    // omission notices in the conversation stream.
                    let label = user_facing_context_label(kind)?;
                    return Some(HistoryMessage {
                        origin_attempt: None,
                        authored_at_unix_ms: event.created_at_unix_ms.max(0),
                        message_id: format!("context-{}", event.seq),
                        role: "notice".into(),
                        blocks: vec![whalerein_hub::HistoryBlock::Notice(
                            whalerein_hub::NoticeContent {
                                category: whalerein_hub::NoticeCategory::Context,
                                state: whalerein_hub::NoticeState::Completed,
                                summary: Some(label.to_string()),
                            },
                        )],
                        text: String::new(),
                    });
                }
                None => {
                    // A user/message without declared source authorship cannot
                    // be trusted as human text.
                    return Some(HistoryMessage {
                        origin_attempt: None,
                        authored_at_unix_ms: event.created_at_unix_ms.max(0),
                        message_id: format!("context-{}", event.seq),
                        role: "notice".into(),
                        blocks: vec![whalerein_hub::HistoryBlock::Notice(
                            whalerein_hub::NoticeContent {
                                category: whalerein_hub::NoticeCategory::Omission,
                                state: whalerein_hub::NoticeState::Completed,
                                summary: Some("Source context is unavailable".to_string()),
                            },
                        )],
                        text: String::new(),
                    });
                }
            }
            let native_id = data.get("id")?.as_str()?.to_string();
            let id = data
                .get("source")
                .and_then(|source| source.get("rpcId"))
                .and_then(Value::as_str)
                .filter(|value| !value.is_empty())
                .unwrap_or(&native_id)
                .to_string();
            let content = data.get("content")?;
            let text = content_text(content);
            let blocks = content_blocks(content);
            if text.trim().is_empty() && blocks.is_empty() {
                return None;
            }
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: id,
                role: "user".into(),
                blocks,
                text,
            })
        }
        "assistant/message" => {
            let message = data.get("message")?;
            let id = message.get("id")?.as_str()?.to_string();
            let content = message.get("content")?;
            let text = content_text(content);
            let blocks = content_blocks(content);
            // `interrupted: null` is absence, not an interrupt marker.
            let interrupted = assistant_message_interrupted(data);
            if text.trim().is_empty() && blocks.is_empty() && !interrupted {
                return None;
            }
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: id,
                role: "assistant".into(),
                blocks,
                text,
            })
        }
        "tool/result" => {
            let data_message = data.get("message");
            let call_id = data_message
                .and_then(|message| message.get("source"))
                .and_then(|source| source.get("callId"))
                .or_else(|| data.get("callId"))
                .or_else(|| data.get("call_id"))
                .and_then(Value::as_str)?;
            let failed = data_message
                .and_then(|message| message.get("isError"))
                .and_then(Value::as_bool)
                .unwrap_or(false)
                || native_error_present(data);
            let content = data_message
                .and_then(|message| message.get("content"))
                .map(content_text)
                .unwrap_or_default();
            let mut result = Vec::new();
            let mut truncated = false;
            if !content.is_empty() {
                let bounded = bound_text(&content, Some(4 * 1024), &mut truncated);
                result.push(whalerein_hub::ToolResultPart::Text { text: bounded });
            }
            // Images and files a tool returned belong to that tool's result, not
            // to the transcript. Keeping them inside the activity lets the shell
            // fold process screenshots under the tool row instead of leaking each
            // one into the main timeline.
            if let Some(parts) = data_message
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(whalerein_hub::HistoryBlock::Attachment(attachment)) =
                        attachment_block(part)
                    {
                        result.push(whalerein_hub::ToolResultPart::Attachment(attachment));
                    }
                }
            }
            let mut blocks = vec![whalerein_hub::HistoryBlock::ToolActivity(
                whalerein_hub::ToolActivity {
                    call_id: call_id.to_string(),
                    name: "Tool".into(),
                    summary: None,
                    progress: None,
                    stages: vec![whalerein_hub::ToolStage::Settlement],
                    result,
                    outcome: if failed {
                        whalerein_hub::ToolOutcome::Failed
                    } else {
                        whalerein_hub::ToolOutcome::Succeeded
                    },
                    failure_code: failed.then(|| "tool_error".into()),
                    questions: Vec::new(),
                },
            )];
            if truncated {
                blocks.push(truncated_tool_output_notice());
            }
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: format!("tool-{}", event.seq),
                role: "tool".into(),
                blocks,
                text: String::new(),
            })
        }
        "tool/ptc-dispatch-start" | "tool/ptc-dispatch" => {
            let call_id = data.get("subCallId").and_then(Value::as_str)?;
            if call_id.is_empty() {
                return None;
            }
            let name = data.get("name").and_then(Value::as_str).unwrap_or("Tool");
            let settlement = event.kind == "tool/ptc-dispatch";
            let failed = data
                .get("isError")
                .and_then(Value::as_bool)
                .unwrap_or(false);
            let mut result = Vec::new();
            let mut truncated = false;
            if settlement {
                if let Some(content) = data.get("content") {
                    let text = content_text(content);
                    if !text.is_empty() {
                        let bounded = bound_text(&text, Some(4 * 1024), &mut truncated);
                        result.push(whalerein_hub::ToolResultPart::Text { text: bounded });
                    }
                    if let Some(parts) = content.as_array() {
                        for part in parts {
                            if let Some(whalerein_hub::HistoryBlock::Attachment(attachment)) =
                                attachment_block(part)
                            {
                                result.push(whalerein_hub::ToolResultPart::Attachment(attachment));
                            }
                        }
                    }
                }
            }
            let mut blocks = vec![whalerein_hub::HistoryBlock::ToolActivity(
                whalerein_hub::ToolActivity {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    summary: if settlement {
                        None
                    } else {
                        whalerein_hub::summarize_tool_arguments(name, data.get("arguments"))
                    },
                    progress: None,
                    stages: vec![if settlement {
                        whalerein_hub::ToolStage::Settlement
                    } else {
                        whalerein_hub::ToolStage::Execution
                    }],
                    result,
                    outcome: if !settlement {
                        whalerein_hub::ToolOutcome::Unspecified
                    } else if failed {
                        whalerein_hub::ToolOutcome::Failed
                    } else {
                        whalerein_hub::ToolOutcome::Succeeded
                    },
                    failure_code: failed.then(|| "tool_error".into()),
                    questions: question_prompts_from_tool_call(name, data.get("arguments")),
                },
            )];
            if truncated {
                blocks.push(truncated_tool_output_notice());
            }
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: format!("tool-ptc-{}", event.seq),
                role: "tool".into(),
                blocks,
                text: String::new(),
            })
        }
        "tool/call" => {
            let call_id = data.get("callId").and_then(Value::as_str)?;
            let name = data.get("name").and_then(Value::as_str).unwrap_or("Tool");
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: format!("tool-call-{}", event.seq),
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: call_id.to_string(),
                        name: name.to_string(),
                        summary: whalerein_hub::summarize_tool_arguments(
                            name,
                            data.get("arguments").or_else(|| data.get("input")),
                        ),
                        progress: None,
                        stages: vec![whalerein_hub::ToolStage::Preparation],
                        result: Vec::new(),
                        outcome: whalerein_hub::ToolOutcome::Unspecified,
                        failure_code: None,
                        questions: question_prompts_from_tool_call(
                            name,
                            data.get("arguments").or_else(|| data.get("input")),
                        ),
                    },
                )],
                text: String::new(),
            })
        }
        "command/run" | "command/done" | "turn/end" => {
            let (category, state, summary) = match event.kind.as_str() {
                "command/run" => {
                    let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                    (
                        whalerein_hub::NoticeCategory::Command,
                        whalerein_hub::NoticeState::Started,
                        if name.is_empty() {
                            "Command started".to_string()
                        } else {
                            format!("Command {name} started")
                        },
                    )
                }
                "command/done" => {
                    let name = data.get("name").and_then(Value::as_str).unwrap_or_default();
                    let failed = data.get("kind").and_then(Value::as_str) == Some("error");
                    let action = if failed { "failed" } else { "completed" };
                    (
                        whalerein_hub::NoticeCategory::Command,
                        if failed {
                            whalerein_hub::NoticeState::Failed
                        } else {
                            whalerein_hub::NoticeState::Completed
                        },
                        if name.is_empty() {
                            format!("Command {action}")
                        } else {
                            format!("Command {name} {action}")
                        },
                    )
                }
                _ => {
                    let max_tokens = data
                        .get("reason")
                        .and_then(|reason| reason.get("kind"))
                        .and_then(Value::as_str)
                        == Some("max-tokens");
                    if !max_tokens {
                        return None;
                    }
                    (
                        whalerein_hub::NoticeCategory::MaxOutput,
                        whalerein_hub::NoticeState::Reached,
                        "Output limit reached".to_string(),
                    )
                }
            };
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: format!("notice-{}", event.seq),
                role: "notice".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Notice(
                    whalerein_hub::NoticeContent {
                        category,
                        state,
                        summary: Some(summary),
                    },
                )],
                text: String::new(),
            })
        }
        "llm/retry" | "llm/retry-started" | "compaction/start" | "compaction/end" => {
            let (category, state, summary) = match event.kind.as_str() {
                "llm/retry" => (
                    whalerein_hub::NoticeCategory::Retry,
                    whalerein_hub::NoticeState::Scheduled,
                    "Model request retry scheduled",
                ),
                "llm/retry-started" => (
                    whalerein_hub::NoticeCategory::Retry,
                    whalerein_hub::NoticeState::Started,
                    "Model request retry started",
                ),
                "compaction/start" => (
                    whalerein_hub::NoticeCategory::Compaction,
                    whalerein_hub::NoticeState::Started,
                    "Compaction started",
                ),
                _ if native_error_present(data) => (
                    whalerein_hub::NoticeCategory::Compaction,
                    whalerein_hub::NoticeState::Failed,
                    "Compaction failed",
                ),
                _ => (
                    whalerein_hub::NoticeCategory::Compaction,
                    whalerein_hub::NoticeState::Completed,
                    "Compaction completed",
                ),
            };
            Some(HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: event.created_at_unix_ms.max(0),
                message_id: format!("notice-{}", event.seq),
                role: "notice".into(),
                blocks: vec![whalerein_hub::HistoryBlock::Notice(
                    whalerein_hub::NoticeContent {
                        category,
                        state,
                        summary: Some(summary.into()),
                    },
                )],
                text: summary.into(),
            })
        }
        _ => None,
    }
}

fn safe_media_type(value: &str) -> String {
    let valid = !value.is_empty()
        && value.len() <= 128
        && value.chars().all(|character| {
            character.is_ascii_alphanumeric() || matches!(character, '/' | '+' | '-' | '.' | '_')
        });
    if valid {
        value.to_string()
    } else {
        String::new()
    }
}

fn safe_attachment_name(value: &str) -> String {
    if value.contains('/') || value.contains('\\') {
        return String::new();
    }
    value
        .chars()
        .filter(|character| !character.is_control())
        .take(128)
        .collect::<String>()
        .trim()
        .to_string()
}

/// Native file references name the stored leaf object exactly, so this keeps
/// DSH's own 255-byte filename bound instead of the shorter public label.
fn native_attachment_name(value: &str) -> Option<String> {
    let cleaned = value
        .chars()
        .filter(|character| !character.is_control())
        .collect::<String>();
    if cleaned.is_empty() {
        return None;
    }
    let mut end = cleaned.len().min(255);
    while end > 0 && !cleaned.is_char_boundary(end) {
        end -= 1;
    }
    Some(cleaned[..end].to_string())
}

fn attachment_block(block: &Value) -> Option<whalerein_hub::HistoryBlock> {
    // DSH normally nests the descriptor, but older projections also carried
    // it directly on the content block.
    let kind = block.get("type").and_then(Value::as_str);
    let nested = block.get("attachment");
    if nested.is_none() && !matches!(kind, Some("image") | Some("file")) {
        return None;
    }
    let attachment = nested.unwrap_or(block);
    let id = attachment
        .get("attachmentId")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let mut media_type = safe_media_type(
        attachment
            .get("mediaType")
            .and_then(Value::as_str)
            .unwrap_or_default(),
    );
    if media_type.is_empty() && kind == Some("file") {
        media_type = "application/octet-stream".into();
    }
    let raw_name = attachment
        .get("name")
        .and_then(Value::as_str)
        .unwrap_or_default();
    let name = safe_attachment_name(raw_name);
    let native_name = native_attachment_name(raw_name);
    let bytes = attachment.get("bytes").and_then(Value::as_u64);
    Some(whalerein_hub::HistoryBlock::Attachment(
        whalerein_hub::AttachmentContent {
            media_type: media_type.clone(),
            name,
            size: bytes.unwrap_or_default(),
            // A missing native id is metadata-only: it must stay visible, but
            // it cannot be opened.
            available: !id.is_empty(),
            native: (!id.is_empty()).then(|| whalerein_hub::NativeAttachmentRef {
                attachment_id: id.to_string(),
                media_type,
                width: attachment
                    .get("width")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok()),
                height: attachment
                    .get("height")
                    .and_then(Value::as_u64)
                    .and_then(|value| u32::try_from(value).ok()),
                bytes,
                name: native_name,
            }),
        },
    ))
}

fn bound_text(text: &str, max_bytes: Option<usize>, truncated: &mut bool) -> String {
    let Some(mut end) = max_bytes.filter(|&limit| text.len() > limit) else {
        return text.to_owned();
    };
    *truncated = true;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_owned()
}

/// Explicit marker for a tool result that the history page budget shortened.
///
/// Canonical content is never rewritten silently: the block-level projection
/// already appends the same notice when it bounds a content block, so a bounded
/// tool result must say so instead of looking like the full output.
fn truncated_tool_output_notice() -> whalerein_hub::HistoryBlock {
    whalerein_hub::HistoryBlock::Notice(whalerein_hub::NoticeContent {
        category: whalerein_hub::NoticeCategory::UnsupportedContent,
        state: whalerein_hub::NoticeState::Completed,
        summary: Some("Tool output truncated to the history page budget".into()),
    })
}

pub(crate) fn content_blocks(content: &Value) -> Vec<whalerein_hub::HistoryBlock> {
    // History pages bound individual blocks to keep the cursor recoverable.
    decode_content_blocks(content, Some(128 * 1024))
}

pub(crate) fn queue_content_blocks(content: &Value) -> Vec<whalerein_hub::HistoryBlock> {
    // Queue reads are complete snapshots. The encrypted result limit applies
    // to the full snapshot, so truncating a block would hide an oversized reply.
    decode_content_blocks(content, None)
}

const ASK_USER_QUESTION_TOOL: &str = "ask_user_question";
const MAX_QUESTION_PROMPTS: usize = 32;
const MAX_QUESTION_PROMPT_TOTAL_BYTES: usize = 32 * 1024;
const MAX_QUESTION_ID_BYTES: usize = 128;
const MAX_QUESTION_TEXT_BYTES: usize = 4 * 1024;
const MAX_QUESTION_HEADER_BYTES: usize = 256;
const MAX_QUESTION_LABEL_BYTES: usize = 256;
const MAX_QUESTION_OPTIONS: usize = 16;

/// Bound one display prompt field and strip control characters. The caller's
/// remaining prompt budget is consumed only for emitted bytes.
fn display_text(value: &str, limit: usize, remaining: &mut usize) -> Option<String> {
    let limit = limit.min(*remaining);
    if limit == 0 {
        return None;
    }
    let mut out = String::new();
    let mut started = false;
    for character in value.chars() {
        let character = if character.is_control() {
            ' '
        } else {
            character
        };
        if !started && character.is_whitespace() {
            continue;
        }
        started = true;
        if out.len() + character.len_utf8() > limit {
            break;
        }
        out.push(character);
    }
    let trimmed = out.trim_end();
    if trimmed.is_empty() {
        return None;
    }
    *remaining = remaining.saturating_sub(trimmed.len());
    Some(trimmed.to_owned())
}

fn question_prompts_from_tool_call(
    name: &str,
    raw_args: Option<&Value>,
) -> Vec<whalerein_hub::ToolQuestionPrompt> {
    // DSH exposes exactly one user-question tool. Matching arbitrary names by
    // substring would turn unrelated raw tool arguments into display content.
    if name != ASK_USER_QUESTION_TOOL {
        return Vec::new();
    }
    let Some(raw) = raw_args else {
        return Vec::new();
    };
    let parsed_owned;
    let obj = match raw {
        Value::Object(_) => raw,
        Value::String(text) => match serde_json::from_str::<Value>(text) {
            Ok(val) => {
                parsed_owned = val;
                &parsed_owned
            }
            Err(_) => return Vec::new(),
        },
        _ => return Vec::new(),
    };
    let Some(items) = obj.get("questions").and_then(Value::as_array) else {
        return Vec::new();
    };
    let mut remaining = MAX_QUESTION_PROMPT_TOTAL_BYTES;
    let mut prompts = Vec::new();
    for item in items.iter().take(MAX_QUESTION_PROMPTS) {
        let Some(id) = item.get("id").and_then(Value::as_str) else {
            continue;
        };
        // The ID is answer-correlation metadata rather than display text, so
        // keep it byte-exact when it is safe; drop prompts with unsafe ids.
        if id.trim().is_empty()
            || id.len() > MAX_QUESTION_ID_BYTES
            || id.chars().any(char::is_control)
            || id.len() > remaining
        {
            continue;
        }
        remaining -= id.len();
        let Some(question) = item
            .get("question")
            .and_then(Value::as_str)
            .and_then(|value| display_text(value, MAX_QUESTION_TEXT_BYTES, &mut remaining))
        else {
            continue;
        };
        let header = item
            .get("header")
            .and_then(Value::as_str)
            .and_then(|value| display_text(value, MAX_QUESTION_HEADER_BYTES, &mut remaining));
        let mut options = Vec::new();
        if let Some(values) = item.get("options").and_then(Value::as_array) {
            for option in values.iter().take(MAX_QUESTION_OPTIONS) {
                let Some(label) = option
                    .get("label")
                    .and_then(Value::as_str)
                    .or_else(|| option.as_str())
                else {
                    continue;
                };
                if let Some(label) = display_text(label, MAX_QUESTION_LABEL_BYTES, &mut remaining) {
                    options.push(label);
                }
            }
        }
        let multi_select = item
            .get("multiSelect")
            .or_else(|| item.get("multi_select"))
            .and_then(Value::as_bool)
            .unwrap_or(false);
        prompts.push(whalerein_hub::ToolQuestionPrompt {
            id: id.to_owned(),
            question,
            header,
            options,
            multi_select,
        });
    }
    prompts
}

fn decode_content_blocks(
    content: &Value,
    max_bytes: Option<usize>,
) -> Vec<whalerein_hub::HistoryBlock> {
    use whalerein_hub::{HistoryBlock, ToolActivity, ToolOutcome, ToolStage};
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    let mut truncated = false;
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(HistoryBlock::Text {
                        text: bound_text(text, max_bytes, &mut truncated),
                    });
                }
            }
            Some("reasoning") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(HistoryBlock::Reasoning {
                        text: bound_text(text, max_bytes, &mut truncated),
                    });
                }
            }
            Some("image") | Some("file") => {
                if let Some(block) = attachment_block(block) {
                    out.push(block);
                }
            }
            Some("tool-call") => {
                let Some(call_id) = block.get("id").and_then(Value::as_str) else {
                    continue;
                };
                let name = block.get("name").and_then(Value::as_str).unwrap_or("Tool");
                let raw_args = block.get("arguments").or_else(|| block.get("input"));
                let questions = question_prompts_from_tool_call(name, raw_args);
                out.push(HistoryBlock::ToolActivity(ToolActivity {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    summary: whalerein_hub::summarize_tool_arguments(name, raw_args),
                    progress: None,
                    stages: vec![ToolStage::Preparation],
                    result: Vec::new(),
                    outcome: ToolOutcome::Unspecified,
                    failure_code: None,
                    questions,
                }));
            }
            _ => {
                let kind = block
                    .get("type")
                    .and_then(Value::as_str)
                    .unwrap_or("unknown");
                out.push(HistoryBlock::Notice(whalerein_hub::NoticeContent {
                    category: whalerein_hub::NoticeCategory::UnsupportedContent,
                    state: whalerein_hub::NoticeState::Completed,
                    summary: Some(format!("Unsupported content block: {kind}")),
                }));
            }
        }
    }
    if truncated {
        out.push(HistoryBlock::Notice(whalerein_hub::NoticeContent {
            category: whalerein_hub::NoticeCategory::UnsupportedContent,
            state: whalerein_hub::NoticeState::Completed,
            summary: Some("Content truncated to the history page budget".into()),
        }));
    }
    out
}

/// Join every text block, ignoring reasoning, images, files and tool calls.
pub fn content_text(content: &Value) -> String {
    let Some(blocks) = content.as_array() else {
        return String::new();
    };
    let mut out = String::new();
    for block in blocks {
        if block.get("type").and_then(Value::as_str) == Some("text") {
            if let Some(text) = block.get("text").and_then(Value::as_str) {
                out.push_str(text);
            }
        }
    }
    out
}

/// Normalize one native assistant stream preview frame (`start`/`chunk`).
///
/// Terminal `end` frames are classified by [`attempt_end`]; their attempt
/// settlement is not the turn outcome (see [`turn_end_committed`]).
pub fn live_from_native_frame(frame: &Value) -> Option<(String, whalerein_hub::LiveUpdate)> {
    use whalerein_hub::{LiveBlockKind, LiveUpdate};
    let attempt = frame.get("attemptId").and_then(Value::as_str)?.to_string();
    match frame.get("type").and_then(Value::as_str)? {
        "start" => Some((
            attempt,
            LiveUpdate::Started {
                turn: frame.get("turn").and_then(Value::as_u64).unwrap_or(0) as u32,
                step: frame.get("step").and_then(Value::as_u64).unwrap_or(0) as u32,
            },
        )),
        "chunk" => {
            let chunk = frame.get("chunk")?;
            let index = chunk
                .get("index")
                .and_then(Value::as_u64)
                .or_else(|| frame.get("index").and_then(Value::as_u64))
                .unwrap_or(0);
            match chunk.get("type").and_then(Value::as_str)? {
                "text-delta" => Some((
                    attempt,
                    LiveUpdate::Delta {
                        block_id: format!("text-{index}"),
                        kind: LiveBlockKind::Text,
                        text: chunk.get("text").and_then(Value::as_str)?.to_string(),
                    },
                )),
                "reasoning-delta" => Some((
                    attempt,
                    LiveUpdate::Delta {
                        block_id: format!("reasoning-{index}"),
                        kind: LiveBlockKind::Reasoning,
                        text: chunk.get("text").and_then(Value::as_str)?.to_string(),
                    },
                )),
                "block-end" => {
                    let block = chunk.get("block")?;
                    let (kind, text) = match block.get("type").and_then(Value::as_str)? {
                        "text" => (LiveBlockKind::Text, block.get("text")?.as_str()?),
                        "reasoning" => (LiveBlockKind::Reasoning, block.get("text")?.as_str()?),
                        _ => return None,
                    };
                    Some((
                        attempt,
                        LiveUpdate::Reset {
                            block_id: format!(
                                "{}-{}",
                                if kind == LiveBlockKind::Reasoning {
                                    "reasoning"
                                } else {
                                    "text"
                                },
                                index
                            ),
                            kind,
                            text: text.to_string(),
                        },
                    ))
                }
                _ => None,
            }
        }
        _ => None,
    }
}

/// Rebuild the provisional attempt carried by a follow-opening baseline.
///
/// DSH's opening snapshot includes a compact process-local prefix for the
/// active assistant attempt (`assistantStream.activeAttempt`). Replaying that
/// prefix as the same `Started` and block updates the frame path emits keeps a
/// reconnecting watcher's accumulated preview complete. The returned revision
/// lets the watch reject frames the baseline already covers.
pub fn live_from_native_baseline(
    baseline: &Value,
) -> Option<(String, i64, Vec<whalerein_hub::LiveUpdate>)> {
    use whalerein_hub::{LiveBlockKind, LiveUpdate};
    let attempt = baseline.get("activeAttempt")?;
    let attempt_id = attempt
        .get("attemptId")
        .and_then(Value::as_str)
        .filter(|id| !id.is_empty())?
        .to_string();
    let revision = baseline
        .get("revision")
        .and_then(Value::as_i64)
        .unwrap_or_default();
    let next_index = attempt.get("nextIndex").and_then(Value::as_u64);
    let mut updates = vec![LiveUpdate::Started {
        turn: attempt.get("turn").and_then(Value::as_u64).unwrap_or(0) as u32,
        step: attempt.get("step").and_then(Value::as_u64).unwrap_or(0) as u32,
    }];
    let Some(stream) = attempt.get("stream").and_then(Value::as_array) else {
        return Some((attempt_id, revision, updates));
    };
    let mut replayed = 0u64;
    for record in stream {
        let record_type = record.get("type").and_then(Value::as_str);
        match record_type {
            Some("chunk") => {
                if next_index.is_some_and(|limit| replayed >= limit) {
                    break;
                }
                if let Some((_, update)) = live_from_native_frame(&serde_json::json!({
                    "type": "chunk", "attemptId": attempt_id, "chunk": record["chunk"],
                })) {
                    updates.push(update);
                }
                replayed += 1;
            }
            Some("text-chunks" | "reasoning-chunks") => {
                let (kind, prefix) = if record_type == Some("text-chunks") {
                    (LiveBlockKind::Text, "text")
                } else {
                    (LiveBlockKind::Reasoning, "reasoning")
                };
                let block_id = format!(
                    "{prefix}-{}",
                    record.get("index").and_then(Value::as_u64).unwrap_or(0)
                );
                let Some(texts) = record.get("texts").and_then(Value::as_array) else {
                    continue;
                };
                for text in texts {
                    if next_index.is_some_and(|limit| replayed >= limit) {
                        break;
                    }
                    if let Some(text) = text.as_str() {
                        updates.push(LiveUpdate::Delta {
                            block_id: block_id.clone(),
                            kind,
                            text: text.to_string(),
                        });
                    }
                    replayed += 1;
                }
            }
            // Tool activity has no provisional projection; its chunks still
            // count toward `nextIndex`, which indexes the complete stream.
            Some("tool-call-chunks") => {
                let count = record
                    .get("args")
                    .and_then(Value::as_array)
                    .map_or(0, Vec::len) as u64;
                replayed = replayed.saturating_add(count);
            }
            _ => {}
        }
    }
    Some((attempt_id, revision, updates))
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn committed_history_keeps_the_source_authoring_time() {
        let mut record = serde_json::json!({
            "type": "assistant/message", "seq": 19,
            "data": { "message": { "id": "message", "content": [{"type": "text", "text": "fixture"}] } }
        });
        let unstamped: WireSessionEvent = serde_json::from_value(record.clone()).unwrap();
        assert_eq!(project_one(&unstamped).unwrap().authored_at_unix_ms, 0);

        for name in ["time", "createdAt"] {
            let stamp = 1_725_000_000_123_i64;
            record[name] = serde_json::json!(stamp);
            let event: WireSessionEvent = serde_json::from_value(record.clone()).unwrap();
            assert_eq!(project_one(&event).unwrap().authored_at_unix_ms, stamp);
            record.as_object_mut().unwrap().remove(name);
        }
    }

    fn event(kind: &str, data: Value) -> WireSessionEvent {
        WireSessionEvent {
            created_at_unix_ms: 0,
            kind: kind.into(),
            seq: 1,
            data,
        }
    }

    #[test]
    fn user_messages_require_the_human_source() {
        let human = event(
            "user/message",
            serde_json::json!({
                "id": "m1",
                "role": "user",
                "source": {"kind": "user", "rpcId": "request-1"},
                "content": [{"type": "text", "text": "hello"}],
            }),
        );
        let human = message_from_event(&human).unwrap();
        assert_eq!(human.text, "hello");
        assert_eq!(human.message_id, "request-1");

        // Declared non-user internal/plugin context injections are dropped
        // silently rather than surfaced as omission notices.
        for kind in [
            "system-inject",
            "runtime-context",
            "time-context",
            "skill-catalog",
            "agent-instructions",
            "todo-reminder",
            "tool-registry",
        ] {
            let injected = event(
                "user/message",
                serde_json::json!({
                    "id": "m2",
                    "role": "user",
                    "source": {"kind": kind},
                    "content": [{"type": "text", "text": "secret context"}],
                }),
            );
            assert!(
                message_from_event(&injected).is_none(),
                "internal source kind {kind} should be dropped silently"
            );
        }

        let unknown_author = event(
            "user/message",
            serde_json::json!({
                "id": "m3",
                "role": "user",
                "source": {},
                "content": [{"type": "text", "text": "private unidentified context"}],
            }),
        );
        let notice = message_from_event(&unknown_author).unwrap();
        assert_eq!(notice.role, "notice");
        assert!(notice.text.is_empty());
        assert!(matches!(
            &notice.blocks[0],
            whalerein_hub::HistoryBlock::Notice(omission)
                if omission.category == whalerein_hub::NoticeCategory::Omission
        ));
    }

    #[test]
    fn question_tool_call_extracts_display_prompts_only_for_question_tools() {
        let blocks = content_blocks(&serde_json::json!([
            {
                "type": "tool-call",
                "id": "call-q",
                "name": "ask_user_question",
                "arguments": "{\"questions\":[{\"id\":\"q1\",\"header\":\"Color\",\"question\":\"Pick a color\",\"options\":[{\"label\":\"Red\"},{\"label\":\"Blue\"}],\"multiSelect\":false}]}"
            },
            {
                "type": "tool-call",
                "id": "call-bash",
                "name": "bash",
                "arguments": {"command": "echo secret", "questions": [{"id": "x", "question": "ignored"}]}
            },
            {
                "type": "tool-call",
                "id": "call-search",
                "name": "search_question_bank",
                "arguments": {"questions": [{"id": "x", "question": "also ignored", "options": [{"label": "Option"}]}]}
            }
        ]));
        assert_eq!(blocks.len(), 3);
        match &blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(activity.questions.len(), 1);
                assert_eq!(activity.questions[0].id, "q1");
                assert_eq!(activity.questions[0].question, "Pick a color");
                assert_eq!(activity.questions[0].header.as_deref(), Some("Color"));
                assert_eq!(activity.questions[0].options, vec!["Red", "Blue"]);
                assert!(!activity.questions[0].multi_select);
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        match &blocks[1] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert!(activity.questions.is_empty());
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
        match &blocks[2] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert!(
                    activity.questions.is_empty(),
                    "a tool whose name merely contains 'question' is not the question tool"
                );
            }
            other => panic!("expected tool activity, got {other:?}"),
        }
    }

    #[test]
    fn question_tool_prompts_are_display_safe_and_bounded() {
        let oversized = format!("Pick\u{1b}[31m a color {}", "x".repeat(8 * 1024));
        let blocks = content_blocks(&serde_json::json!([
            {
                "type": "tool-call",
                "id": "call-q",
                "name": "ask_user_question",
                "arguments": serde_json::json!({
                    "questions": [
                        {
                            "id": "q1",
                            "header": "Choice\u{7f}",
                            "question": oversized,
                            "options": [
                                {"label": "Red\u{1b}[0m"},
                                {"label": "Blue\u{0}"}
                            ],
                            "multi_select": true
                        },
                        {
                            "id": "bad\u{1b}",
                            "question": "this prompt has an unsafe id"
                        },
                        {
                            "id": "q2",
                            "question": "Pick another",
                            "multi_select": true
                        }
                    ]
                }).to_string()
            }
        ]));
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &blocks[0] else {
            panic!("expected tool activity");
        };
        assert_eq!(activity.questions.len(), 2);
        let first = &activity.questions[0];
        assert_eq!(first.id, "q1");
        assert!(
            !first.question.chars().any(char::is_control),
            "question text must not carry control characters"
        );
        assert!(
            first.question.len() <= 4 * 1024,
            "oversized question text must be bounded: {}",
            first.question.len()
        );
        assert!(first.question.starts_with("Pick"));
        assert_eq!(
            first.header.as_deref(),
            Some("Choice"),
            "control characters are stripped from the header"
        );
        assert_eq!(first.options, vec!["Red [0m", "Blue"]);
        assert!(first.multi_select);
        assert_eq!(activity.questions[1].id, "q2");
        assert!(activity.questions[1].multi_select);
    }

    #[test]
    fn ptc_question_dispatch_forwards_prompts_only_for_the_question_tool() {
        let arguments = serde_json::json!({
            "questions": [{
                "id": "q1",
                "header": "Choice",
                "question": "Pick one",
                "options": [{"label": "A"}, {"label": "B"}],
                "multiSelect": true
            }]
        });
        let start = message_from_event(&event(
            "tool/ptc-dispatch-start",
            serde_json::json!({
                "subCallId": "sub-1",
                "name": "ask_user_question",
                "arguments": arguments.clone()
            }),
        ))
        .expect("ptc start");
        let whalerein_hub::HistoryBlock::ToolActivity(start_activity) = &start.blocks[0] else {
            panic!("expected tool activity");
        };
        assert_eq!(start_activity.questions.len(), 1);
        assert_eq!(start_activity.questions[0].id, "q1");
        assert_eq!(start_activity.questions[0].question, "Pick one");
        assert_eq!(start_activity.questions[0].options, vec!["A", "B"]);
        assert!(start_activity.questions[0].multi_select);

        let done = message_from_event(&event(
            "tool/ptc-dispatch",
            serde_json::json!({
                "subCallId": "sub-1",
                "name": "ask_user_question",
                "arguments": arguments.clone(),
                "isError": false,
                "content": [{"type": "text", "text": "{\"answers\":[{\"id\":\"q1\",\"selected\":[\"A\"]}]}"}]
            }),
        ))
        .expect("ptc done");
        let whalerein_hub::HistoryBlock::ToolActivity(done_activity) = &done.blocks[0] else {
            panic!("expected tool activity");
        };
        assert_eq!(done_activity.questions.len(), 1);
        assert_eq!(done_activity.questions[0].question, "Pick one");

        let other = message_from_event(&event(
            "tool/ptc-dispatch-start",
            serde_json::json!({
                "subCallId": "sub-2",
                "name": "search_question_bank",
                "arguments": arguments
            }),
        ))
        .expect("ptc other");
        let whalerein_hub::HistoryBlock::ToolActivity(other_activity) = &other.blocks[0] else {
            panic!("expected tool activity");
        };
        assert!(other_activity.questions.is_empty());

        let direct = message_from_event(&event(
            "tool/call",
            serde_json::json!({
                "callId": "call-q",
                "name": "ask_user_question",
                "arguments": "{\"questions\":[{\"id\":\"q1\",\"question\":\"Pick one\"}]}"
            }),
        ))
        .expect("direct tool call");
        let whalerein_hub::HistoryBlock::ToolActivity(direct_activity) = &direct.blocks[0] else {
            panic!("expected tool activity");
        };
        assert_eq!(direct_activity.questions.len(), 1);
        assert_eq!(direct_activity.questions[0].question, "Pick one");
    }

    #[test]
    fn assistant_reasoning_and_tool_calls_are_not_text() {
        let assistant = event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "a1",
                    "content": [
                        {"type": "reasoning", "text": "hidden"},
                        {"type": "text", "text": "visible"},
                        {"type": "tool-call", "id": "t", "name": "x", "arguments": "{}"}
                    ]
                }
            }),
        );
        assert_eq!(message_from_event(&assistant).unwrap().text, "visible");
    }

    #[test]
    fn assistant_content_projects_text_reasoning_and_tool_blocks() {
        let blocks = content_blocks(&serde_json::json!([
            {"type": "reasoning", "text": "why"},
            {"type": "text", "text": "answer"},
            {"type": "tool-call", "id": "call-1", "name": "bash"},
            {"type": "image", "attachment": {"id": "ignored"}},
            {"type": "file", "attachment": {
                "attachmentId": "att-1", "mediaType": "text/plain",
                "name": "note.txt", "bytes": 5
            }}
        ]));
        assert_eq!(blocks.len(), 5);
        assert!(
            matches!(&blocks[0], whalerein_hub::HistoryBlock::Reasoning { text } if text == "why")
        );
        assert!(
            matches!(&blocks[1], whalerein_hub::HistoryBlock::Text { text } if text == "answer")
        );
        assert!(matches!(
            &blocks[2],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.call_id == "call-1" && activity.name == "bash"
        ));
        assert!(matches!(
            &blocks[3],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if !attachment.available && attachment.native.is_none()
        ));
        assert!(matches!(
            &blocks[4],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if attachment.available
                    && attachment.native.as_ref().is_some_and(|native| {
                        native.attachment_id == "att-1"
                            && native.media_type == "text/plain"
                            && native.width.is_none()
                            && native.height.is_none()
                            && native.bytes == Some(5)
                            && native.name.as_deref() == Some("note.txt")
                    })
        ));
    }

    #[test]
    fn queue_text_remains_complete_while_history_blocks_stay_bounded() {
        let text = "x".repeat(128 * 1024) + "界";
        let content = serde_json::json!([{ "type": "text", "text": text }]);

        let queue = queue_content_blocks(&content);
        assert!(matches!(
            queue.as_slice(),
            [whalerein_hub::HistoryBlock::Text { text: complete }] if complete == &text
        ));

        let history = content_blocks(&content);
        assert!(matches!(
            history.as_slice(),
            [whalerein_hub::HistoryBlock::Text { text: bounded }, whalerein_hub::HistoryBlock::Notice(_)]
                if bounded == &text[..128 * 1024]
        ));
    }

    #[test]
    fn generic_files_default_to_octet_stream() {
        let blocks = content_blocks(&serde_json::json!([
            {"type": "file", "attachment": {
                "attachmentId": "sha256:file", "name": "blob.bin", "bytes": 9
            }}
        ]));
        assert!(matches!(
            &blocks[0],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if attachment.media_type == "application/octet-stream"
                    && attachment.native.as_ref().is_some_and(|native| {
                        native.media_type == "application/octet-stream"
                    })
        ));
    }

    #[test]
    fn native_file_names_keep_the_stored_leaf_bound() {
        let long = "n".repeat(200);
        let blocks = content_blocks(&serde_json::json!([
            {"type": "file", "attachment": {
                "attachmentId": "sha256:long", "mediaType": "application/pdf",
                "name": long, "bytes": 9
            }}
        ]));
        assert!(matches!(
            &blocks[0],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if attachment.name == "n".repeat(128)
                    && attachment.native.as_ref().is_some_and(|native| {
                        native.name.as_deref() == Some(long.as_str())
                            && native.bytes == Some(9)
                    })
        ));
    }

    #[test]
    fn tool_results_and_notices_project_to_ordered_blocks() {
        let tool = WireSessionEvent {
            created_at_unix_ms: 0,
            kind: "tool/result".into(),
            seq: 7,
            data: serde_json::json!({
                "message": {
                    "id": "m",
                    "source": {"callId": "call-1"},
                    "content": [
                        {"type": "text", "text": "done"},
                        {"type": "image", "attachment": {
                            "attachmentId": "sha256:abc", "mediaType": "image/webp",
                            "bytes": 44, "width": 1, "height": 1, "name": "p.png"
                        }}
                    ]
                }
            }),
        };
        let message = message_from_event(&tool).expect("tool result");
        assert_eq!(message.role, "tool");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.call_id == "call-1"
                    && activity.outcome == whalerein_hub::ToolOutcome::Succeeded
        ));
        // The attachment belongs to the tool result, so it stays folded inside
        // the activity instead of becoming a sibling timeline block.
        assert_eq!(
            message.blocks.len(),
            1,
            "a tool result image must not add a top-level block: {:?}",
            message.blocks
        );
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
            panic!("tool activity");
        };
        assert!(matches!(
            &activity.result[1],
            whalerein_hub::ToolResultPart::Attachment(attachment)
                if attachment.name == "p.png"
                    && attachment.size == 44
                    && attachment.native.as_ref().is_some_and(|native| {
                        native.width == Some(1)
                            && native.height == Some(1)
                            && native.bytes == Some(44)
                            && native.name.as_deref() == Some("p.png")
                    })
        ));
        let notice = WireSessionEvent {
            created_at_unix_ms: 0,
            kind: "llm/retry".into(),
            seq: 8,
            data: serde_json::json!({"retryId": "r", "retry": 1, "maxRetries": 3}),
        };
        let message = message_from_event(&notice).expect("notice");
        assert_eq!(message.role, "notice");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Retry
        ));
    }

    #[test]
    fn repeated_images_in_tool_results_stay_folded_under_their_tool_rows() {
        // A real DSH transcript reads the same golden screenshot in several
        // steps, so the identical attachment id appears in several
        // `tool/result` events. Each occurrence must stay inside its own tool
        // activity: pushing them to the top level produced three copies of the
        // image in the main timeline.
        let attachment = serde_json::json!({
            "type": "image",
            "attachment": {
                "attachmentId": "sha256:93de4ad5",
                "mediaType": "image/jpeg",
                "bytes": 103_803,
                "width": 786,
                "height": 1704,
                "name": "attention-capsule__iphone_light.png"
            }
        });
        let mut image_entries = 0;
        for seq in 0..3 {
            let event = WireSessionEvent {
                created_at_unix_ms: 0,
                kind: "tool/result".into(),
                seq,
                data: serde_json::json!({
                    "message": {
                        "id": format!("m{seq}"),
                        "source": {"callId": format!("call-{seq}")},
                        "content": [{"type": "text", "text": "read_image"}, attachment.clone()]
                    }
                }),
            };
            let message = message_from_event(&event).expect("tool result");
            assert_eq!(
                message.blocks.len(),
                1,
                "tool result {seq} leaked a top-level block: {:?}",
                message.blocks
            );
            let whalerein_hub::HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
                panic!("expected tool activity");
            };
            assert!(
                activity.result.iter().any(|part| matches!(
                    part,
                    whalerein_hub::ToolResultPart::Attachment(attachment)
                        if attachment.name == "attention-capsule__iphone_light.png"
                            && attachment.media_type == "image/jpeg"
                            && attachment.size == 103_803
                )),
                "the tool result must carry its attachment"
            );
            image_entries += 1;
        }
        assert_eq!(image_entries, 3, "every repeated occurrence is represented");
    }
}

#[cfg(test)]
mod live_tests {
    use super::*;

    #[test]
    fn native_frames_keep_reasoning_and_text_blocks_separate() {
        let reasoning = serde_json::json!({
            "type": "chunk", "attemptId": "a1", "revision": 2, "index": 0,
            "chunk": {"type": "reasoning-delta", "index": 0, "text": "think"}
        });
        assert_eq!(
            live_from_native_frame(&reasoning),
            Some((
                "a1".into(),
                whalerein_hub::LiveUpdate::Delta {
                    block_id: "reasoning-0".into(),
                    kind: whalerein_hub::LiveBlockKind::Reasoning,
                    text: "think".into(),
                }
            ))
        );
        let text = serde_json::json!({
            "type": "chunk", "attemptId": "a1", "revision": 3, "index": 1,
            "chunk": {"type": "text-delta", "index": 1, "text": "answer"}
        });
        assert_eq!(
            live_from_native_frame(&text),
            Some((
                "a1".into(),
                whalerein_hub::LiveUpdate::Delta {
                    block_id: "text-1".into(),
                    kind: whalerein_hub::LiveBlockKind::Text,
                    text: "answer".into(),
                }
            ))
        );
        let reset = serde_json::json!({
            "type": "chunk", "attemptId": "a1", "revision": 4, "index": 0,
            "chunk": {"type": "block-end", "index": 0, "block": {"type": "reasoning", "text": "full"}}
        });
        assert_eq!(
            live_from_native_frame(&reset),
            Some((
                "a1".into(),
                whalerein_hub::LiveUpdate::Reset {
                    block_id: "reasoning-0".into(),
                    kind: whalerein_hub::LiveBlockKind::Reasoning,
                    text: "full".into(),
                }
            ))
        );
        let end = serde_json::json!({
            "type": "end", "attemptId": "a1", "revision": 5,
            "outcome": {"kind": "committed", "eventType": "assistant/message", "seq": 9}
        });
        assert!(
            live_from_native_frame(&end).is_none(),
            "terminal frames are not preview frames; attempt_end classifies them"
        );
    }

    #[test]
    fn turn_end_reason_is_the_authoritative_turn_outcome() {
        for (reason, expected, label) in [
            (serde_json::json!({"kind": "completed"}), true, "completed"),
            (
                serde_json::json!({"kind": "max-tokens"}),
                true,
                "max-tokens",
            ),
            (
                serde_json::json!({"kind": "error", "error": {"message": "provider down", "code": "UNKNOWN"}}),
                false,
                "error",
            ),
            (
                serde_json::json!({"kind": "aborted", "reason": {"kind": "user"}}),
                false,
                "aborted",
            ),
            (
                serde_json::json!({"kind": "interrupted"}),
                false,
                "interrupted",
            ),
            (serde_json::json!({"kind": "blocked"}), false, "blocked"),
            (serde_json::json!({"kind": "forked"}), false, "forked"),
            (
                serde_json::json!({"kind": "plugin-extended"}),
                false,
                "unknown kind",
            ),
            (serde_json::Value::Null, false, "null reason"),
        ] {
            assert_eq!(
                turn_end_committed(&serde_json::json!({"turn": 1, "reason": reason})),
                expected,
                "turn/end reason {label}"
            );
        }
        assert!(
            !turn_end_committed(&serde_json::json!({"turn": 1})),
            "a turn/end without a reason must not claim completion"
        );
    }

    #[test]
    fn attempt_end_frames_classify_settlement_not_turn_completion() {
        let end = |outcome: serde_json::Value| {
            serde_json::json!({
                "type": "end", "attemptId": "a1", "revision": 5, "index": 2,
                "outcome": outcome
            })
        };
        assert_eq!(
            attempt_end(&end(serde_json::json!({
                "kind": "committed", "eventType": "assistant/message", "seq": 9
            }))),
            Some(AttemptEnd::Message { seq: Some(9) })
        );
        assert_eq!(
            attempt_end(&end(serde_json::json!({
                "kind": "committed", "eventType": "assistant/attempt", "seq": 9
            }))),
            Some(AttemptEnd::Attempt),
            "a failed LLM attempt settlement is not a committed turn"
        );
        assert_eq!(
            attempt_end(&end(serde_json::json!({"kind": "abandoned"}))),
            Some(AttemptEnd::Abandoned)
        );
        assert_eq!(
            attempt_end(&end(serde_json::json!({
                "kind": "committed", "eventType": "unknown", "seq": 9
            }))),
            Some(AttemptEnd::Unknown),
            "an unknown durable settlement type must not claim success"
        );
        assert_eq!(
            attempt_end(&end(serde_json::json!({"kind": "mystery"}))),
            Some(AttemptEnd::Unknown)
        );
        assert_eq!(
            attempt_end(&serde_json::json!({"type": "chunk", "attemptId": "a1"})),
            None
        );
        assert_eq!(
            attempt_end(&serde_json::json!({
                "type": "end", "attemptId": "", "outcome": {"kind": "abandoned"}
            })),
            None,
            "an end frame without an attempt identity cannot be emitted"
        );
    }

    #[test]
    fn assistant_baseline_replays_accumulated_text_reasoning_and_completed_blocks() {
        use whalerein_hub::{LiveBlockKind, LiveUpdate};
        let baseline = serde_json::json!({
            "revision": 9,
            "activeAttempt": {
                "attemptId": "a1", "startedAfterSeq": 1, "turn": 2, "step": 3,
                "nextIndex": 6,
                "stream": [
                    {"type":"reasoning-chunks","time0":1,"index":0,"dt":[1,1],"texts":["think ","more"]},
                    {"type":"tool-call-chunks","time0":3,"index":1,"dt":[],"id":"call","name":"read","args":["{","}"]},
                    {"type":"chunk","time":4,"chunk":{"type":"text-delta","index":2,"text":"ans"}},
                    {"type":"chunk","time":5,"chunk":{
                        "type":"block-end","index":2,"block":{"type":"text","text":"answer"}
                    }},
                    {"type":"chunk","time":6,"chunk":{"type":"text-delta","index":3,"text":"beyond"}}
                ]
            }
        });
        let (attempt, revision, updates) = live_from_native_baseline(&baseline).unwrap();
        assert_eq!((attempt.as_str(), revision), ("a1", 9));
        assert_eq!(
            updates,
            vec![
                LiveUpdate::Started { turn: 2, step: 3 },
                LiveUpdate::Delta {
                    block_id: "reasoning-0".into(),
                    kind: LiveBlockKind::Reasoning,
                    text: "think ".into(),
                },
                LiveUpdate::Delta {
                    block_id: "reasoning-0".into(),
                    kind: LiveBlockKind::Reasoning,
                    text: "more".into(),
                },
                LiveUpdate::Delta {
                    block_id: "text-2".into(),
                    kind: LiveBlockKind::Text,
                    text: "ans".into(),
                },
                LiveUpdate::Reset {
                    block_id: "text-2".into(),
                    kind: LiveBlockKind::Text,
                    text: "answer".into(),
                },
            ]
        );
    }

    #[test]
    fn assistant_baseline_requires_an_attempt_and_honors_its_chunk_bound() {
        use whalerein_hub::{LiveBlockKind, LiveUpdate};
        assert!(live_from_native_baseline(&serde_json::json!({"revision": 3})).is_none());
        assert!(live_from_native_baseline(&serde_json::json!({
            "revision": 3,
            "activeAttempt": {"attemptId": "", "turn": 1, "step": 1}
        }))
        .is_none());

        let (attempt, revision, updates) = live_from_native_baseline(&serde_json::json!({
            "revision": 2,
            "activeAttempt": {
                "attemptId": "a2", "nextIndex": 1,
                "stream": [
                    {"type":"text-chunks","time0":1,"index":0,"dt":[1],"texts":["first","second"]},
                    {"type":"mystery"},
                    {"type":"text-chunks","index":0}
                ]
            }
        }))
        .unwrap();
        assert_eq!((attempt.as_str(), revision), ("a2", 2));
        assert_eq!(
            updates,
            vec![
                LiveUpdate::Started { turn: 0, step: 0 },
                LiveUpdate::Delta {
                    block_id: "text-0".into(),
                    kind: LiveBlockKind::Text,
                    text: "first".into(),
                },
            ]
        );

        let (attempt, revision, updates) = live_from_native_baseline(&serde_json::json!({
            "activeAttempt": {
                "attemptId": "a3",
                "stream": [
                    {"type":"tool-call-chunks","index":0},
                    {"type":"chunk","chunk":{"type":"block-start","index":0,"blockType":"text"}},
                    {"type":"reasoning-chunks","index":1,"dt":[],"texts":["why"]},
                    {"type":"chunk","chunk":{"type":"text-delta","index":2,"text":"ok"}}
                ]
            }
        }))
        .unwrap();
        assert_eq!((attempt.as_str(), revision), ("a3", 0));
        assert_eq!(
            updates,
            vec![
                LiveUpdate::Started { turn: 0, step: 0 },
                LiveUpdate::Delta {
                    block_id: "reasoning-1".into(),
                    kind: LiveBlockKind::Reasoning,
                    text: "why".into(),
                },
                LiveUpdate::Delta {
                    block_id: "text-2".into(),
                    kind: LiveBlockKind::Text,
                    text: "ok".into(),
                },
            ]
        );

        let (attempt, revision, updates) = live_from_native_baseline(&serde_json::json!({
            "revision": 7,
            "activeAttempt": {"attemptId": "a4", "turn": 2, "step": 3}
        }))
        .unwrap();
        assert_eq!((attempt.as_str(), revision), ("a4", 7));
        assert_eq!(updates, vec![LiveUpdate::Started { turn: 2, step: 3 }]);
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    fn event(kind: &str, data: Value) -> WireSessionEvent {
        WireSessionEvent {
            created_at_unix_ms: 0,
            kind: kind.into(),
            seq: 1,
            data,
        }
    }

    #[test]
    fn command_and_max_output_events_project_to_notices() {
        let started = message_from_event(&event(
            "command/run",
            serde_json::json!({"commandId": "c", "name": "build"}),
        ))
        .expect("command start");
        assert!(matches!(
            &started.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Command
                    && notice.state == whalerein_hub::NoticeState::Started
        ));
        let failed = message_from_event(&event(
            "command/done",
            serde_json::json!({"commandId": "c", "name": "build", "kind": "error"}),
        ))
        .expect("command done");
        assert!(matches!(
            &failed.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.state == whalerein_hub::NoticeState::Failed
        ));
        let max = message_from_event(&event(
            "turn/end",
            serde_json::json!({"reason": {"kind": "max-tokens"}}),
        ))
        .expect("max output");
        assert!(matches!(
            &max.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::MaxOutput
        ));
        assert!(message_from_event(&event(
            "turn/end",
            serde_json::json!({"reason": {"kind": "completed"}}),
        ))
        .is_none());
    }

    #[test]
    fn ptc_subcalls_settle_as_structured_tool_activity() {
        let start = message_from_event(&event(
            "tool/ptc-dispatch-start",
            serde_json::json!({"subCallId": "sub-1", "name": "search"}),
        ))
        .expect("ptc start");
        assert!(matches!(
            &start.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.call_id == "sub-1"
                    && activity.stages == vec![whalerein_hub::ToolStage::Execution]
        ));
        let done = message_from_event(&event(
            "tool/ptc-dispatch",
            serde_json::json!({
                "subCallId": "sub-1", "name": "search", "isError": false,
                "content": [{"type": "text", "text": "found"}]
            }),
        ))
        .expect("ptc done");
        assert!(matches!(
            &done.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.outcome == whalerein_hub::ToolOutcome::Succeeded
                    && activity.summary.is_none()
                    && matches!(&activity.result[0], whalerein_hub::ToolResultPart::Text { text } if text == "found")
        ));
    }

    #[test]
    fn dsh_tool_calls_emit_argument_summaries_and_settlements_omit_placeholders() {
        let call = message_from_event(&event(
            "tool/call",
            serde_json::json!({
                "callId": "c1",
                "name": "bash",
                "arguments": {"command": "cargo test"}
            }),
        ))
        .expect("tool/call");
        assert!(matches!(
            &call.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.summary.as_deref() == Some("cargo test")
        ));

        let ptc_start = message_from_event(&event(
            "tool/ptc-dispatch-start",
            serde_json::json!({
                "subCallId": "s1",
                "name": "read",
                "arguments": {"file_path": "src/main.rs"}
            }),
        ))
        .expect("ptc start");
        assert!(matches!(
            &ptc_start.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.summary.as_deref() == Some("src/main.rs")
        ));

        let result = message_from_event(&event(
            "tool/result",
            serde_json::json!({
                "callId": "c1",
                "message": {"content": [{"type": "text", "text": "ok"}]}
            }),
        ))
        .expect("tool/result");
        assert!(matches!(
            &result.blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.summary.is_none()
        ));

        let history_blocks = content_blocks(&serde_json::json!([
            {"type": "tool-call", "id": "h1", "name": "grep", "input": {"pattern": "TODO"}}
        ]));
        assert!(matches!(
            &history_blocks[0],
            whalerein_hub::HistoryBlock::ToolActivity(activity)
                if activity.summary.as_deref() == Some("TODO")
        ));
    }

    #[test]
    fn null_interrupted_is_absence_for_empty_assistant_messages() {
        // `interrupted: null` carries no marker: an empty assistant event must
        // not become a committed empty row, while a real marker still projects.
        let empty = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "interrupted": null,
                "message": {"id": "a1", "content": []}
            }),
        ));
        assert!(
            empty.is_none(),
            "explicit null interrupted must be absence: {empty:?}"
        );
        let interrupted = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "interrupted": true,
                "message": {"id": "a2", "content": []}
            }),
        ));
        assert!(
            interrupted.is_some(),
            "a real interrupt marker must still project the message"
        );
    }

    #[test]
    fn an_explicit_json_null_error_is_absence_not_a_failed_outcome() {
        // JSON `null` carries no error: an explicit null member must not turn a
        // successful native settlement into a failed projection.
        let result = message_from_event(&event(
            "tool/result",
            serde_json::json!({
                "callId": "c1",
                "error": null,
                "message": {"isError": false, "content": [{"type": "text", "text": "ok"}]}
            }),
        ))
        .expect("tool/result");
        match &result.blocks[0] {
            whalerein_hub::HistoryBlock::ToolActivity(activity) => {
                assert_eq!(
                    activity.outcome,
                    whalerein_hub::ToolOutcome::Succeeded,
                    "explicit null error must not mean a failed tool result"
                );
                assert_eq!(activity.failure_code, None);
            }
            other => panic!("expected tool activity, got {other:?}"),
        }

        let end = message_from_event(&event("compaction/end", serde_json::json!({"error": null})))
            .expect("compaction/end");
        match &end.blocks[0] {
            whalerein_hub::HistoryBlock::Notice(notice) => assert_eq!(
                notice.state,
                whalerein_hub::NoticeState::Completed,
                "explicit null error must not mean a failed compaction"
            ),
            other => panic!("expected notice, got {other:?}"),
        }
    }

    #[test]
    fn a_bounded_tool_result_is_marked_as_truncated() {
        let output = "x".repeat(5_000);
        let result = message_from_event(&event(
            "tool/result",
            serde_json::json!({
                "callId": "c1",
                "message": {"content": [{"type": "text", "text": output}]}
            }),
        ))
        .expect("tool result");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &result.blocks[0] else {
            panic!("expected tool activity");
        };
        let whalerein_hub::ToolResultPart::Text { text } = &activity.result[0] else {
            panic!("expected text result");
        };
        assert_eq!(text.len(), 4 * 1024, "the projected result stays bounded");
        assert!(
            result.blocks.iter().any(|block| matches!(
                block,
                whalerein_hub::HistoryBlock::Notice(notice)
                    if notice.summary.as_deref()
                        == Some("Tool output truncated to the history page budget")
            )),
            "a bounded tool result must tell the reader it was truncated"
        );
    }

    #[test]
    fn a_bounded_ptc_settlement_is_marked_as_truncated() {
        let output = "y".repeat(5_000);
        let settled = message_from_event(&event(
            "tool/ptc-dispatch",
            serde_json::json!({
                "subCallId": "sub-1",
                "name": "search",
                "isError": false,
                "content": [{"type": "text", "text": output}]
            }),
        ))
        .expect("ptc settlement");
        let whalerein_hub::HistoryBlock::ToolActivity(activity) = &settled.blocks[0] else {
            panic!("expected tool activity");
        };
        let whalerein_hub::ToolResultPart::Text { text } = &activity.result[0] else {
            panic!("expected text result");
        };
        assert_eq!(
            text.len(),
            4 * 1024,
            "the projected settlement stays bounded"
        );
        assert!(
            settled.blocks.iter().any(|block| matches!(
                block,
                whalerein_hub::HistoryBlock::Notice(notice)
                    if notice.summary.as_deref()
                        == Some("Tool output truncated to the history page budget")
            )),
            "a bounded settlement must tell the reader it was truncated"
        );
    }

    #[test]
    fn a_scheduled_retry_is_cancelled_when_its_step_ends() {
        let mut projection = Projection::default();
        let scheduled = projection.messages(&event(
            "llm/retry",
            serde_json::json!({"retryId": "r1", "turn": 2, "step": 3, "retry": 1, "maxRetries": 3}),
        ));
        assert!(matches!(
            &scheduled[0].blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.state == whalerein_hub::NoticeState::Scheduled
        ));
        let ended = projection.messages(&event(
            "step/end",
            serde_json::json!({"turn": 2, "step": 3}),
        ));
        assert!(ended.iter().any(|message| matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.state == whalerein_hub::NoticeState::Cancelled
        )));
    }

    #[test]
    fn two_cancelled_retries_get_distinct_notice_ids() {
        let mut projection = Projection::default();
        let mut first = event(
            "llm/retry",
            serde_json::json!({"retryId": "r1", "turn": 2, "step": 3}),
        );
        first.seq = 1;
        projection.messages(&first);
        let mut second = event(
            "llm/retry",
            serde_json::json!({"retryId": "r2", "turn": 2, "step": 3}),
        );
        second.seq = 2;
        projection.messages(&second);
        let mut ended = event("step/end", serde_json::json!({"turn": 2, "step": 3}));
        ended.seq = 3;

        let messages = projection.messages(&ended);
        let cancelled: Vec<&whalerein_hub::HistoryMessage> = messages
            .iter()
            .filter(|message| {
                matches!(
                    &message.blocks[0],
                    whalerein_hub::HistoryBlock::Notice(notice)
                        if notice.state == whalerein_hub::NoticeState::Cancelled
                )
            })
            .collect();
        assert_eq!(cancelled.len(), 2);
        let ids: std::collections::BTreeSet<&str> = cancelled
            .iter()
            .map(|message| message.message_id.as_str())
            .collect();
        assert_eq!(
            ids.len(),
            2,
            "cancelled retries must keep distinct identities"
        );
    }

    #[test]
    fn a_started_retry_is_not_cancelled_by_step_end() {
        let mut projection = Projection::default();
        projection.messages(&event(
            "llm/retry",
            serde_json::json!({"retryId": "r1", "turn": 2, "step": 3}),
        ));
        projection.messages(&event(
            "llm/retry-started",
            serde_json::json!({"retryId": "r1", "turn": 2, "step": 3}),
        ));
        assert!(
            projection.retries.is_empty(),
            "started retries must be removed from the pending retry map"
        );
        let ended = projection.messages(&event(
            "step/end",
            serde_json::json!({"turn": 2, "step": 3}),
        ));
        assert!(!ended.iter().any(|message| matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.state == whalerein_hub::NoticeState::Cancelled
        )));
    }

    #[test]
    fn user_images_are_history_attachments_not_body_text() {
        let message = message_from_event(&event(
            "user/message",
            serde_json::json!({
                "id": "u1", "source": {"kind": "user"},
                "content": [
                    {"type": "text", "text": "look"},
                    {"type": "image", "attachment": {
                        "attachmentId": "sha256:x", "mediaType": "image/png",
                        "bytes": 3, "width": 1, "height": 1, "name": "a.png"
                    }}
                ]
            }),
        ))
        .expect("user message");
        assert!(matches!(
            &message.blocks[1],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if attachment.name == "a.png"
                    && attachment.native.as_ref().is_some_and(|native| {
                        native.attachment_id == "sha256:x"
                            && native.width == Some(1)
                            && native.height == Some(1)
                            && native.bytes == Some(3)
                            && native.name.as_deref() == Some("a.png")
                    })
        ));
    }

    #[test]
    fn context_sources_keep_specific_labels() {
        let message = message_from_event(&event(
            "user/message",
            serde_json::json!({
                "id": "ctx-1",
                "source": {"kind": "plan-mode"},
                "content": [{"type": "text", "text": "private plan body"}]
            }),
        ))
        .expect("context");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Context
                    && notice.summary.as_deref() == Some("Plan mode context updated")
        ));
        assert!(!message.text.contains("private"));
    }

    #[test]
    fn unknown_content_blocks_and_truncation_are_visible() {
        let huge = "x".repeat(140 * 1024);
        let message = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "m1",
                    "content": [
                        {"type": "text", "text": huge},
                        {"type": "future_block", "payload": "opaque"}
                    ]
                }
            }),
        ))
        .expect("message");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Text { text } if text.len() == 128 * 1024
        ));
        assert!(message.blocks.iter().any(|block| matches!(
            block,
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::UnsupportedContent
                    && notice.summary.as_deref() == Some("Unsupported content block: future_block")
        )));
        assert!(message.blocks.iter().any(|block| matches!(
            block,
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.summary.as_deref()
                    == Some("Content truncated to the history page budget")
        )));
    }

    #[test]
    fn attachments_without_identity_stay_visible_but_unavailable() {
        let message = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "m2",
                    "content": [
                        {"type": "text", "text": "look"},
                        {
                            "type": "image",
                            "attachment": {
                                "mediaType": "image/png",
                                "name": "../secret.png",
                                "bytes": 9
                            }
                        }
                    ]
                }
            }),
        ))
        .expect("message");
        assert!(matches!(
            &message.blocks[1],
            whalerein_hub::HistoryBlock::Attachment(attachment)
                if !attachment.available
                    && attachment.native.is_none()
                    && attachment.name.is_empty()
                    && attachment.size == 9
        ));
    }

    #[test]
    fn assistant_message_without_text_preserves_non_text_blocks() {
        // DSH content blocks use `reasoning` and `tool-call`. The earlier
        // fixture used non-DSH names, which only proved that unknown blocks
        // become notices and would have passed if real reasoning or tool-call
        // blocks were dropped.
        let reasoning_only = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "m-reason",
                    "content": [
                        {"type": "reasoning", "text": "checking state"}
                    ]
                }
            }),
        ))
        .expect("reasoning-only assistant message must not be dropped");
        assert!(matches!(
            reasoning_only.blocks.as_slice(),
            [whalerein_hub::HistoryBlock::Reasoning { text }] if text == "checking state"
        ));

        let tool_only = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "m-tool",
                    "content": [
                        {"type": "tool-call", "id": "call-1", "name": "read_file", "arguments": "{}"}
                    ]
                }
            }),
        ))
        .expect("tool-call-only assistant message must not be dropped");
        assert!(matches!(
            tool_only.blocks.as_slice(),
            [whalerein_hub::HistoryBlock::ToolActivity(activity)]
                if activity.call_id == "call-1" && activity.name == "read_file"
        ));

        let attachment_only = message_from_event(&event(
            "assistant/message",
            serde_json::json!({
                "message": {
                    "id": "m-img",
                    "content": [
                        {
                            "type": "image",
                            "attachment": {
                                "mediaType": "image/png",
                                "bytes": 12
                            }
                        }
                    ]
                }
            }),
        ))
        .expect("attachment-only assistant message must not be dropped");
        assert!(matches!(
            attachment_only.blocks.as_slice(),
            [whalerein_hub::HistoryBlock::Attachment(attachment)] if !attachment.available
        ));
    }
}
