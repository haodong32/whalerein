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

/// Extract one normalized message from a durable Session event.
pub fn message_from_event(event: &WireSessionEvent) -> Option<HistoryMessage> {
    let data = &event.data;
    match event.kind.as_str() {
        "user/message" => {
            let source_kind = data
                .get("source")
                .and_then(|source| source.get("kind"))
                .and_then(Value::as_str)
                .unwrap_or("user");
            if source_kind != "user" {
                // Synthetic injected context is model-visible, not a human
                // message; a phone conversation should not replay it.
                return None;
            }
            let id = data.get("id")?.as_str()?.to_string();
            let text = content_text(data.get("content")?);
            if text.trim().is_empty() {
                return None;
            }
            Some(HistoryMessage {
                message_id: id,
                role: "user".into(),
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
                text,
            })
        }
        _ => None,
    }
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
                "source": {"kind": "user"},
                "content": [{"type": "text", "text": "hello"}],
            }),
        );
        assert_eq!(message_from_event(&human).unwrap().text, "hello");

        let injected = event(
            "user/message",
            serde_json::json!({
                "id": "m2",
                "role": "user",
                "source": {"kind": "system-inject"},
                "content": [{"type": "text", "text": "secret context"}],
            }),
        );
        assert!(message_from_event(&injected).is_none());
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
}
