//! Wire content-block decoding for the one non-normalized payload that stays
//! on the RFC v1 wire: queue rows.
//!
//! `session.history` and every watch notification carry normalized
//! `HistoryMessage` JSON, but `queue.read` keeps the App Server content-block
//! vocabulary so a queued prompt round-trips exactly (including attachments and
//! the `ask_user_question` display prompts). This module converts that payload
//! into the Hub block types; it never interprets projection state.

use serde_json::Value;
use whalerein_hub::HistoryBlock;

/// The one App Server tool whose arguments carry user-question display prompts.
const ASK_USER_QUESTION_TOOL: &str = "ask_user_question";
const MAX_QUESTION_PROMPTS: usize = 32;
const MAX_QUESTION_PROMPT_TOTAL_BYTES: usize = 32 * 1024;
const MAX_QUESTION_ID_BYTES: usize = 128;
const MAX_QUESTION_TEXT_BYTES: usize = 4 * 1024;
const MAX_QUESTION_HEADER_BYTES: usize = 256;
const MAX_QUESTION_LABEL_BYTES: usize = 256;
const MAX_QUESTION_OPTIONS: usize = 16;

pub(super) fn queue_content_blocks(content: &Value) -> Vec<HistoryBlock> {
    // Queue reads are complete snapshots. The encrypted result limit applies
    // to the full snapshot, so truncating a block would hide an oversized reply.
    decode_content_blocks(content)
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
/// App Server's own 255-byte filename bound instead of the shorter public label.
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

fn attachment_block(block: &Value) -> Option<HistoryBlock> {
    // App Server normally nests the descriptor, but older projections also
    // carried it directly on the content block.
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
    Some(HistoryBlock::Attachment(whalerein_hub::AttachmentContent {
        media_type: media_type.clone(),
        name,
        size: bytes.unwrap_or_default(),
        // A missing native id is metadata-only: it must stay visible, but it
        // cannot be opened.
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
    }))
}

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
    // App Server exposes exactly one user-question tool. Matching arbitrary
    // names by substring would turn unrelated raw tool arguments into display
    // content.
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

fn decode_content_blocks(content: &Value) -> Vec<HistoryBlock> {
    use whalerein_hub::{ToolActivity, ToolOutcome, ToolStage};
    let Some(blocks) = content.as_array() else {
        return Vec::new();
    };
    let mut out = Vec::new();
    for block in blocks {
        match block.get("type").and_then(Value::as_str) {
            Some("text") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(HistoryBlock::Text {
                        text: text.to_owned(),
                    });
                }
            }
            Some("reasoning") => {
                if let Some(text) = block.get("text").and_then(Value::as_str) {
                    out.push(HistoryBlock::Reasoning {
                        text: text.to_owned(),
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
    out
}

#[cfg(test)]
mod tests {
    use super::*;
    use serde_json::json;

    #[test]
    fn queued_content_keeps_text_attachments_and_unknown_markers() {
        let blocks = queue_content_blocks(&json!([
            {"type": "text", "text": "fixture"},
            {"type": "reasoning", "text": "thinking"},
            {"type": "image", "attachment": {
                "attachmentId": "native-image", "mediaType": "image/png",
                "name": "fixture.png", "bytes": 12
            }},
            {"type": "file", "name": "notes.txt"},
            {"type": "future"}
        ]));
        assert_eq!(blocks.len(), 5);
        assert!(matches!(&blocks[0], HistoryBlock::Text { text } if text == "fixture"));
        assert!(matches!(&blocks[1], HistoryBlock::Reasoning { text } if text == "thinking"));
        assert!(matches!(
            &blocks[2],
            HistoryBlock::Attachment(attachment)
                if attachment.native.as_ref().is_some_and(|native| native.attachment_id == "native-image")
                    && attachment.size == 12
        ));
        assert!(matches!(
            &blocks[3],
            HistoryBlock::Attachment(attachment)
                if attachment.media_type == "application/octet-stream"
        ));
        assert!(matches!(
            &blocks[4],
            HistoryBlock::Notice(notice) if notice.summary.as_deref() == Some("Unsupported content block: future")
        ));
    }

    #[test]
    fn queued_tool_call_keeps_its_display_prompts() {
        let blocks = queue_content_blocks(&json!([{
            "type": "tool-call", "id": "call-1", "name": ASK_USER_QUESTION_TOOL,
            "arguments": {"questions": [{
                "id": "q1", "question": "Pick one\u{0}", "header": "Header",
                "options": ["A", "B"], "multiSelect": true
            }]}
        }]));
        let HistoryBlock::ToolActivity(tool) = &blocks[0] else {
            panic!("expected tool activity");
        };
        assert_eq!(tool.call_id, "call-1");
        assert_eq!(tool.questions.len(), 1);
        assert_eq!(tool.questions[0].question, "Pick one");
        assert_eq!(tool.questions[0].options, ["A", "B"]);
        assert!(tool.questions[0].multi_select);
        // Non-question tools never expose display prompts.
        let blocks = queue_content_blocks(&json!([{
            "type": "tool-call", "id": "call-2", "name": "bash", "arguments": {"command": "ls"}
        }]));
        let HistoryBlock::ToolActivity(tool) = &blocks[0] else {
            panic!("expected tool activity");
        };
        assert!(tool.questions.is_empty());
        assert!(tool.summary.is_some());
    }
}
