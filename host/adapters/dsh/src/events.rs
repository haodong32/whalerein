//! Normalization of DSH durable events and live assistant frames.
//!
//! DSH stays authoritative for its sessions and questions. This module only
//! projects native records into the Host vocabulary; it never invents a
//! message, an answer or a live position the source did not report.

use serde_json::Value;
use sha2::{Digest, Sha256};

use whalerein_hub::{HistoryMessage, NativeSessionId, QuestionOption, QuestionRequest};

use crate::protocol::{
    WirePendingQuestion, WireQuestionProjection, WireSessionEvent, WireSettledQuestion,
};

#[derive(Default)]
struct RetryRecord {
    turn: Option<u64>,
    step: Option<u64>,
    started: bool,
}

/// Stateful projection for retries, which need a cancellation notice when a
/// step or turn ends before the scheduled retry starts.
#[derive(Default)]
pub struct Projection {
    retries: std::collections::HashMap<String, RetryRecord>,
}

impl Projection {
    pub fn messages(&mut self, event: &WireSessionEvent) -> Vec<HistoryMessage> {
        let started_retry = event.kind == "llm/retry-started";
        let scheduled_retry = event.kind == "llm/retry";
        let mut out = project_one(event).into_iter().collect::<Vec<_>>();
        if scheduled_retry {
            let Some(id) = event.data.get("retryId").and_then(Value::as_str) else {
                return out;
            };
            self.retries.insert(
                id.to_string(),
                RetryRecord {
                    turn: event.data.get("turn").and_then(Value::as_u64),
                    step: event.data.get("step").and_then(Value::as_u64),
                    started: false,
                },
            );
        }
        if started_retry {
            if let Some(id) = event.data.get("retryId").and_then(Value::as_str) {
                if let Some(retry) = self.retries.get_mut(id) {
                    retry.started = true;
                }
            }
        }
        if event.kind == "step/end" || event.kind == "turn/end" {
            let turn = event.data.get("turn").and_then(Value::as_u64);
            let step = event.data.get("step").and_then(Value::as_u64);
            let cancelled: Vec<String> = self
                .retries
                .iter()
                .filter(|(_, retry)| !retry.started && retry.turn == turn)
                .filter(|(_, retry)| event.kind == "turn/end" || retry.step == step)
                .map(|(id, _)| id.clone())
                .collect();
            for id in cancelled {
                self.retries.remove(&id);
                out.push(HistoryMessage {
                    message_id: format!("notice-retry-cancelled-{}", event.seq),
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
        }
        out
    }
}
/// Project one durable Session event with no cross-event retry state.
pub fn message_from_event(event: &WireSessionEvent) -> Option<HistoryMessage> {
    Projection::default().messages(event).into_iter().next()
}

/// One transient assistant frame. The synthetic Host `SourceEvent` vocabulary
/// has no provisional variant yet, so previews are exposed through
/// [`crate::connection::DshConnection::previews`] and never published as
/// committed history.
#[derive(Clone, Debug, PartialEq, Eq)]
pub enum PreviewEvent {
    Start {
        attempt: String,
        turn: u32,
        step: u32,
        started_after_seq: i64,
    },
    Delta {
        attempt: String,
        index: u64,
        text: String,
    },
    /// The source restarted a stream revision; the prior provisional text is
    /// invalid.
    Reset { attempt: String, reason: String },
    End {
        attempt: String,
        committed_seq: Option<i64>,
        abandoned: bool,
    },
}

fn context_label(source_kind: &str) -> Option<&'static str> {
    Some(match source_kind {
        "runtime-context" => "Runtime context updated",
        "skill-invocation" => "Skill catalog updated",
        "system-prompt" => "System prompt context updated",
        "model-selection" => "Model selection context updated",
        "tool-registry" => "Tool catalog updated",
        "action-cards" => "Action cards updated",
        "working-directory" => "Working directory context updated",
        "user-approval" => "Approval context updated",
        "agent-message" => "Agent context updated",
        "subagent-settled" => "Subagent context updated",
        "plan-mode" => "Plan mode context updated",
        "schedule" => "Schedule context updated",
        "ptc-mode" => "Tool execution mode context updated",
        "compact-checkpoint" => "Compaction checkpoint updated",
        "cordis-host-runner" => "Host runner context updated",
        "user-question-reply" => "Question reply context updated",
        "team-message" => "Team context updated",
        "goal" => "Goal context updated",
        "session-reference" => "Session reference context updated",
        "webhook" => "Webhook context updated",
        _ => return None,
    })
}

/// Extract one normalized message from a durable Session event.
fn project_one(event: &WireSessionEvent) -> Option<HistoryMessage> {
    let data = &event.data;
    match event.kind.as_str() {
        "user/message" => {
            let source_kind = data
                .get("source")
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("user");
            if source_kind != "user" {
                // Injected context is model-visible but not authored by the
                // human. Expose only a fixed safe label, never its body.
                let label = context_label(source_kind);
                return Some(HistoryMessage {
                    message_id: format!("context-{}", event.seq),
                    role: "notice".into(),
                    blocks: vec![whalerein_hub::HistoryBlock::Notice(
                        whalerein_hub::NoticeContent {
                            category: if label.is_some() {
                                whalerein_hub::NoticeCategory::Context
                            } else {
                                whalerein_hub::NoticeCategory::Omission
                            },
                            state: whalerein_hub::NoticeState::Completed,
                            summary: Some(
                                label.unwrap_or("Source context is unavailable").to_string(),
                            ),
                        },
                    )],
                    text: String::new(),
                });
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
                message_id: id,
                role: "user".into(),
                blocks,
                text,
            })
        }
        "assistant/message" => {
            let message = data.get("message")?;
            let id = message.get("id")?.as_str()?.to_string();
            let text = content_text(message.get("content")?);
            if text.trim().is_empty() && data.get("interrupted").is_none() {
                return None;
            }
            Some(HistoryMessage {
                message_id: id,
                role: "assistant".into(),
                blocks: content_blocks(message.get("content")?),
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
                || data.get("error").is_some();
            let content = data_message
                .and_then(|message| message.get("content"))
                .map(content_text)
                .unwrap_or_default();
            let mut result = Vec::new();
            if !content.is_empty() {
                result.push(whalerein_hub::ToolResultPart::Text { text: content });
            }
            let mut blocks = vec![whalerein_hub::HistoryBlock::ToolActivity(
                whalerein_hub::ToolActivity {
                    call_id: call_id.to_string(),
                    name: "Tool".into(),
                    summary: Some(
                        if failed {
                            "Tool failed"
                        } else {
                            "Tool completed"
                        }
                        .into(),
                    ),
                    progress: None,
                    stages: vec![whalerein_hub::ToolStage::Settlement],
                    result,
                    outcome: if failed {
                        whalerein_hub::ToolOutcome::Failed
                    } else {
                        whalerein_hub::ToolOutcome::Succeeded
                    },
                    failure_code: failed.then(|| "tool_error".into()),
                },
            )];
            if let Some(parts) = data_message
                .and_then(|message| message.get("content"))
                .and_then(Value::as_array)
            {
                for part in parts {
                    if let Some(block) = attachment_block(part) {
                        blocks.push(block);
                    }
                }
            }
            Some(HistoryMessage {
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
            if settlement {
                if let Some(content) = data.get("content") {
                    let text = content_text(content);
                    if !text.is_empty() {
                        result.push(whalerein_hub::ToolResultPart::Text { text });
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
            Some(HistoryMessage {
                message_id: format!("tool-ptc-{}", event.seq),
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: call_id.to_string(),
                        name: name.to_string(),
                        summary: Some(if settlement {
                            if failed {
                                "Tool failed"
                            } else {
                                "Tool completed"
                            }
                            .to_string()
                        } else {
                            name.to_string()
                        }),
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
                    },
                )],
                text: String::new(),
            })
        }
        "tool/call" => {
            let call_id = data.get("callId").and_then(Value::as_str)?;
            let name = data.get("name").and_then(Value::as_str).unwrap_or("Tool");
            Some(HistoryMessage {
                message_id: format!("tool-call-{}", event.seq),
                role: "tool".into(),
                blocks: vec![whalerein_hub::HistoryBlock::ToolActivity(
                    whalerein_hub::ToolActivity {
                        call_id: call_id.to_string(),
                        name: name.to_string(),
                        summary: Some(name.to_string()),
                        progress: None,
                        stages: vec![whalerein_hub::ToolStage::Preparation],
                        result: Vec::new(),
                        outcome: whalerein_hub::ToolOutcome::Unspecified,
                        failure_code: None,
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
                _ if data.get("error").is_some() => (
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

fn bound_text(text: String, truncated: &mut bool) -> String {
    const MAX_BLOCK_BYTES: usize = 64 * 1024;
    if text.len() <= MAX_BLOCK_BYTES {
        return text;
    }
    *truncated = true;
    let mut end = MAX_BLOCK_BYTES;
    while end > 0 && !text.is_char_boundary(end) {
        end -= 1;
    }
    text[..end].to_string()
}

pub(crate) fn content_blocks(content: &Value) -> Vec<whalerein_hub::HistoryBlock> {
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
                        text: bound_text(text.to_string(), &mut truncated),
                    });
                }
            }
            Some("reasoning") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(HistoryBlock::Reasoning {
                        text: bound_text(text.to_string(), &mut truncated),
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
                out.push(HistoryBlock::ToolActivity(ToolActivity {
                    call_id: call_id.to_string(),
                    name: name.to_string(),
                    summary: Some(name.to_string()),
                    progress: None,
                    stages: vec![ToolStage::Preparation],
                    result: Vec::new(),
                    outcome: ToolOutcome::Unspecified,
                    failure_code: None,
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

/// Normalize one native assistant stream frame (`start`/`chunk`/`end`).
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
        "end" => {
            let outcome = frame.get("outcome");
            Some((
                attempt,
                LiveUpdate::Ended {
                    committed: outcome.and_then(|v| v.get("kind")).and_then(Value::as_str)
                        == Some("committed"),
                    committed_seq: outcome.and_then(|v| v.get("seq")).and_then(Value::as_i64),
                },
            ))
        }
        _ => None,
    }
}

/// Normalize one `assistant/preview` notification into the adapter-neutral
/// live vocabulary. Only displayable text/reasoning crosses this seam.
pub fn live_from_preview(data: &Value) -> Option<whalerein_hub::LiveUpdate> {
    use whalerein_hub::{LiveBlockKind, LiveUpdate};
    let phase = data.get("phase").and_then(Value::as_str)?;
    match phase {
        "start" => {
            let reply = data
                .get("reply_id")
                .and_then(Value::as_str)
                .unwrap_or_default();
            let mut parts = reply.split(':');
            let turn = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            let step = parts.next().and_then(|v| v.parse().ok()).unwrap_or(0);
            Some(LiveUpdate::Started { turn, step })
        }
        "chunk" => {
            let block_id = data
                .get("block_id")
                .and_then(Value::as_str)
                .unwrap_or("text")
                .to_string();
            let kind = match data.get("block_kind").and_then(Value::as_str) {
                Some("BLOCK_KIND_TEXT") => LiveBlockKind::Text,
                Some("BLOCK_KIND_REASONING") => LiveBlockKind::Reasoning,
                _ => return None,
            };
            if let Some(text) = data.get("block_text").and_then(Value::as_str) {
                return Some(LiveUpdate::Reset {
                    block_id,
                    kind,
                    text: text.to_string(),
                });
            }
            let text = data.get("text").and_then(Value::as_str)?;
            if text.is_empty() {
                return None;
            }
            Some(LiveUpdate::Delta {
                block_id,
                kind,
                text: text.to_string(),
            })
        }
        "end" => Some(LiveUpdate::Ended {
            committed: data.get("outcome").and_then(Value::as_str) == Some("committed"),
            committed_seq: data.get("native_commit_seq").and_then(Value::as_i64),
        }),
        _ => None,
    }
}

/// Map one live assistant-stream frame.
pub fn preview_from_frame(frame: &Value) -> Option<PreviewEvent> {
    let kind = frame.get("type")?.as_str()?;
    let attempt = frame.get("attemptId")?.as_str()?.to_string();
    match kind {
        "start" => Some(PreviewEvent::Start {
            attempt,
            turn: frame.get("turn").and_then(Value::as_u64).unwrap_or(0) as u32,
            step: frame.get("step").and_then(Value::as_u64).unwrap_or(0) as u32,
            started_after_seq: frame
                .get("startedAfterSeq")
                .and_then(Value::as_i64)
                .unwrap_or(0),
        }),
        "chunk" => {
            let chunk = frame.get("chunk")?;
            let text = chunk.get("text").and_then(Value::as_str).unwrap_or("");
            if chunk.get("type").and_then(Value::as_str) != Some("text-delta") || text.is_empty() {
                return None;
            }
            Some(PreviewEvent::Delta {
                attempt,
                index: frame.get("index").and_then(Value::as_u64).unwrap_or(0),
                text: text.to_string(),
            })
        }
        "end" => {
            let outcome = frame.get("outcome");
            let outcome_kind = outcome
                .and_then(|value| value.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("abandoned");
            let committed_seq = outcome
                .and_then(|value| value.get("seq"))
                .and_then(Value::as_i64);
            Some(PreviewEvent::End {
                attempt,
                committed_seq,
                abandoned: outcome_kind == "abandoned",
            })
        }
        _ => None,
    }
}

/// Stable correlation guard for one question item. The adapter recomputes it
/// before an answer so a recycled or edited projection cannot answer another
/// request.
pub fn question_guard(
    instance: &str,
    session: &str,
    call_id: &str,
    item_id: &str,
    version: i64,
) -> String {
    let mut hasher = Sha256::new();
    hasher.update(
        format!("whalerein-hub/dsh-question/v1|{instance}|{session}|{call_id}|{item_id}|{version}")
            .as_bytes(),
    );
    hex::encode(hasher.finalize())
}

/// Project active questions into Host requests. One request is one question
/// item so an answer can name exactly one option set.
pub fn question_requests(
    instance: &str,
    session: &NativeSessionId,
    projection: &WireQuestionProjection,
) -> Vec<QuestionRequest> {
    let mut out = Vec::new();
    for pending in &projection.active {
        for item in &pending.questions {
            let native_id = native_question_id(&pending.call_id, &item.id);
            let version = 1;
            out.push(QuestionRequest {
                native_guard: question_guard(
                    instance,
                    session.0.as_str(),
                    &pending.call_id,
                    &item.id,
                    version,
                ),
                native_id,
                session: session.clone(),
                turn: None,
                prompt: item.question.clone(),
                options: item
                    .options
                    .iter()
                    .map(|option| QuestionOption {
                        id: option.label.clone(),
                        label: option.label.clone(),
                    })
                    .collect(),
                allows_free_text: true,
                answers: Some(if item.multi_select { 0 } else { 1 }),
                version,
                expires_at_unix_ms: 0,
            });
        }
    }
    out
}

pub fn native_question_id(call_id: &str, item_id: &str) -> String {
    format!("{call_id}\u{1f}{item_id}")
}

pub fn split_native_question_id(native_id: &str) -> Option<(&str, &str)> {
    native_id.split_once('\u{1f}')
}

/// Whether a committed question settlement carries exactly this answer.
pub fn committed_question_result(
    projection: &WireQuestionProjection,
    call_id: &str,
    item_id: &str,
    selected: &[String],
    custom: Option<&str>,
) -> Option<bool> {
    let settled = projection
        .settled
        .iter()
        .find(|settled| settled.call_id == call_id)?;
    Some(settled_matches(settled, item_id, selected, custom))
}

pub fn settled_matches(
    settled: &WireSettledQuestion,
    item_id: &str,
    selected: &[String],
    custom: Option<&str>,
) -> bool {
    let Some(answer) = settled.answers.iter().find(|answer| answer.id == item_id) else {
        // A batch with no entry for this item is a skip, which only matches an
        // explicitly empty selection.
        return selected.is_empty() && custom.is_none();
    };
    let mut expected = selected.to_vec();
    expected.sort();
    let mut actual = answer.selected.clone();
    actual.sort();
    expected == actual && answer.custom.as_deref() == custom
}

/// One active pending question batch is still answerable.
pub fn pending_by_call_id<'a>(
    projection: &'a WireQuestionProjection,
    call_id: &str,
) -> Option<&'a WirePendingQuestion> {
    projection
        .active
        .iter()
        .find(|pending| pending.call_id == call_id)
}

#[cfg(test)]
mod tests {
    use super::*;

    fn event(kind: &str, data: Value) -> WireSessionEvent {
        WireSessionEvent {
            kind: kind.into(),
            seq: 1,
            time: 1,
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

        let injected = event(
            "user/message",
            serde_json::json!({
                "id": "m2",
                "role": "user",
                "source": {"kind": "system-inject"},
                "content": [{"type": "text", "text": "secret context"}],
            }),
        );
        let notice = message_from_event(&injected).expect("context notice");
        assert_eq!(notice.role, "notice");
        assert!(matches!(
            &notice.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Omission
        ));
        assert!(!notice.text.contains("secret context"));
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
    fn preview_only_emits_text_deltas() {
        let start = serde_json::json!({"type": "start", "attemptId": "a", "turn": 2, "step": 1, "startedAfterSeq": 9});
        assert!(matches!(
            preview_from_frame(&start),
            Some(PreviewEvent::Start { turn: 2, .. })
        ));
        let delta = serde_json::json!({"type": "chunk", "attemptId": "a", "index": 3, "chunk": {"type": "text-delta", "text": "hi"}});
        assert_eq!(
            preview_from_frame(&delta),
            Some(PreviewEvent::Delta {
                attempt: "a".into(),
                index: 3,
                text: "hi".into()
            })
        );
        let tool = serde_json::json!({"type": "chunk", "attemptId": "a", "index": 4, "chunk": {"type": "tool-call-delta"}});
        assert!(preview_from_frame(&tool).is_none());
    }

    #[test]
    fn guards_bind_every_component() {
        let base = question_guard("i", "s", "c", "q", 1);
        assert_ne!(base, question_guard("i", "s", "c", "q", 2));
        assert_ne!(base, question_guard("i", "s", "c2", "q", 1));
        assert_eq!(base.len(), 64);
    }

    #[test]
    fn committed_result_compares_selection_and_custom_text() {
        let projection = WireQuestionProjection {
            active: vec![],
            settled: vec![WireSettledQuestion {
                call_id: "c".into(),
                answers: vec![crate::protocol::WireAnswerItem {
                    id: "q".into(),
                    selected: vec!["B".into(), "A".into()],
                    custom: Some("other".into()),
                }],
            }],
        };
        assert_eq!(
            committed_question_result(
                &projection,
                "c",
                "q",
                &["A".into(), "B".into()],
                Some("other")
            ),
            Some(true)
        );
        assert_eq!(
            committed_question_result(&projection, "c", "q", &["A".into()], Some("other")),
            Some(false)
        );
        assert_eq!(
            committed_question_result(&projection, "missing", "q", &[], None),
            None
        );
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
            kind: "tool/result".into(),
            seq: 7,
            time: 0,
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
        assert!(matches!(
            &message.blocks[1],
            whalerein_hub::HistoryBlock::Attachment(attachment)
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
            kind: "llm/retry".into(),
            seq: 8,
            time: 0,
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
            "outcome": {"kind": "committed", "seq": 9}
        });
        assert_eq!(
            live_from_native_frame(&end),
            Some((
                "a1".into(),
                whalerein_hub::LiveUpdate::Ended {
                    committed: true,
                    committed_seq: Some(9),
                }
            ))
        );
    }
    #[test]
    fn reasoning_and_text_previews_keep_distinct_blocks_and_resets() {
        let reasoning = serde_json::json!({
            "phase": "chunk", "block_id": "reasoning-0",
            "block_kind": "BLOCK_KIND_REASONING", "text": "think"
        });
        assert_eq!(
            live_from_preview(&reasoning),
            Some(whalerein_hub::LiveUpdate::Delta {
                block_id: "reasoning-0".into(),
                kind: whalerein_hub::LiveBlockKind::Reasoning,
                text: "think".into(),
            })
        );
        let reset = serde_json::json!({
            "phase": "chunk", "block_id": "text-1",
            "block_kind": "BLOCK_KIND_TEXT", "block_text": "full"
        });
        assert_eq!(
            live_from_preview(&reset),
            Some(whalerein_hub::LiveUpdate::Reset {
                block_id: "text-1".into(),
                kind: whalerein_hub::LiveBlockKind::Text,
                text: "full".into(),
            })
        );
        let end =
            serde_json::json!({"phase": "end", "outcome": "committed", "native_commit_seq": 9});
        assert_eq!(
            live_from_preview(&end),
            Some(whalerein_hub::LiveUpdate::Ended {
                committed: true,
                committed_seq: Some(9),
            })
        );
        assert_eq!(
            live_from_preview(&serde_json::json!({
                "phase": "chunk", "block_kind": "BLOCK_KIND_TEXT",
                "text": "x", "block_id": "text-0"
            })),
            Some(whalerein_hub::LiveUpdate::Delta {
                block_id: "text-0".into(),
                kind: whalerein_hub::LiveBlockKind::Text,
                text: "x".into(),
            })
        );
        assert!(live_from_preview(&serde_json::json!({
            "phase": "chunk", "block_kind": "BLOCK_KIND_TOOL", "text": "x"
        }))
        .is_none());
    }
}

#[cfg(test)]
mod projection_tests {
    use super::*;

    fn event(kind: &str, data: Value) -> WireSessionEvent {
        WireSessionEvent {
            kind: kind.into(),
            seq: 1,
            time: 0,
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
            serde_json::json!({"reason": {"kind": "stop"}}),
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
                    && matches!(&activity.result[0], whalerein_hub::ToolResultPart::Text { text } if text == "found")
        ));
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
                "source": {"kind": "tool-registry"},
                "content": [{"type": "text", "text": "private catalog"}]
            }),
        ))
        .expect("context");
        assert!(matches!(
            &message.blocks[0],
            whalerein_hub::HistoryBlock::Notice(notice)
                if notice.category == whalerein_hub::NoticeCategory::Context
                    && notice.summary.as_deref() == Some("Tool catalog updated")
        ));
        assert!(!message.text.contains("private"));
    }

    #[test]
    fn unknown_content_blocks_and_truncation_are_visible() {
        let huge = "x".repeat(70 * 1024);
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
            whalerein_hub::HistoryBlock::Text { text } if text.len() == 64 * 1024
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
}
