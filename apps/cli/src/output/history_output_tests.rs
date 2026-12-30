use super::*;
use whalerein_core::conversation::content_block::{
    AttachmentContent, Content, ReasoningContent, TextContent,
};
use whalerein_core::conversation::{ContentBlock, ConversationMessage, MessageRole};
use whalerein_core::history::HistoryContinuation;

fn key() -> SessionKey {
    SessionKey::new("host-1", "session-1").unwrap()
}

fn message(id: &str, text: &str, reasoning: Option<&str>) -> ConversationMessage {
    let mut blocks = Vec::new();
    if let Some(reasoning) = reasoning {
        blocks.push(ContentBlock {
            block_id: "reasoning".into(),
            content: Some(Content::Reasoning(ReasoningContent {
                text: reasoning.into(),
            })),
        });
    }
    blocks.push(ContentBlock {
        block_id: "text".into(),
        content: Some(Content::Text(TextContent { text: text.into() })),
    });
    ConversationMessage {
        message_id: id.into(),
        role: MessageRole::Assistant,
        blocks,
        authored_at_unix_ms: 1,
        delivery_id: None,
    }
}

fn page() -> HistoryPage {
    HistoryPage {
        source: HistorySource::Online,
        projection: "projection-1".into(),
        complete: false,
        messages: vec![
            message("m-2", "second", Some("private reasoning")),
            message("m-3", "third", None),
        ],
        activities: vec![],
        continuation: Some("continuation-token".parse::<HistoryContinuation>().unwrap()),
    }
}

#[test]
fn history_human_defaults_to_text_and_labels_its_source_and_continuation() {
    let text = render_history_page(&key(), &page(), false);
    assert!(text.contains("Source: online"), "{text}");
    assert!(text.contains("Projection: projection-1"), "{text}");
    assert!(text.contains("[ASSISTANT] second"), "{text}");
    assert!(text.contains("[ASSISTANT] third"), "{text}");
    assert!(!text.contains("private reasoning"), "{text}");
    assert!(!text.contains("[reasoning]"), "{text}");
    assert!(text.contains("Continuation: continuation-token"), "{text}");
    assert!(text.contains("--continuation continuation-token"), "{text}");
    let shown = render_history_page(&key(), &page(), true);
    assert!(shown.contains("[reasoning] private reasoning"), "{shown}");
}

#[test]
fn history_json_identifies_source_continuation_and_attachment_save_action() {
    let mut page = page();
    page.messages[0].blocks.push(ContentBlock {
        block_id: "file".into(),
        content: Some(Content::Attachment(AttachmentContent {
            media_type: "image/png".into(),
            name: "shot.png".into(),
            size: 42,
            available: true,
            attachment_ref: "opaque-ref".into(),
            cache_key: String::new(),
            width: 0,
            height: 0,
        })),
    });
    let value = history_page_data(&key(), &page, false);
    assert_eq!(value["source"], "online");
    assert_eq!(value["projection"], "projection-1");
    assert_eq!(value["complete"], false);
    assert_eq!(value["continuation"], "continuation-token");
    assert_eq!(value["messages"][0]["message_id"], "m-2");
    assert_eq!(value["messages"][0]["blocks"].as_array().unwrap().len(), 2);
    assert_eq!(value["messages"][0]["blocks"][1]["type"], "attachment");
    assert_eq!(value["attachments"][0]["name"], "shot.png");
    assert_eq!(value["attachments"][0]["reference"], "opaque-ref");
    let save = value["attachments"][0]["save_command"].as_str().unwrap();
    assert!(
        save.starts_with("whalerein session download session-1 opaque-ref"),
        "{save}"
    );
    assert!(save.contains("--host host-1"), "{save}");
    assert!(!value.to_string().contains("private reasoning"));
}

#[test]
fn exact_history_output_uses_the_same_reasoning_policy() {
    let reference = MessageReference::new(key(), "m-2", "locator:m-2", "projection-1").unwrap();
    let message = message("m-2", "second", Some("private reasoning"));
    let value = history_message_data(&key(), &reference, &message, false);
    assert_eq!(value["source"], "online");
    assert_eq!(value["message"]["message_id"], "m-2");
    assert!(!value.to_string().contains("private reasoning"));
    let text = render_history_message(&key(), &reference, &message, false);
    assert!(text.contains("Source: online"), "{text}");
    assert!(!text.contains("private reasoning"), "{text}");
    assert!(text.contains("Reference: "), "{text}");
    let shown = history_message_data(&key(), &reference, &message, true);
    assert!(shown.to_string().contains("private reasoning"));
}

#[test]
fn shell_quoting_neutralizes_hostile_scoped_arguments() {
    assert_eq!(shell_quote("plain-value_1"), "plain-value_1");
    assert_eq!(shell_quote(""), "''");
    assert_eq!(shell_quote("a b"), "'a b'");
    assert_eq!(shell_quote("a'b"), "'a'\\''b'");
    assert_eq!(shell_quote("$(rm -rf /)"), "'$(rm -rf /)'");
    assert_eq!(shell_quote("x; echo pwned"), "'x; echo pwned'");
    assert_eq!(shell_quote("line\nbreak"), "'line\nbreak'");
}

#[test]
fn an_expired_history_continuation_points_at_a_restart() {
    let command = Command::History {
        session: "session-1".into(),
        cache: false,
        continuation: Some("stale".into()),
        message: None,
        max_messages: None,
        max_bytes: None,
    };
    let outcome = core_error_outcome(
        &command,
        whalerein_core::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
            message: "history changed".into(),
        },
    );
    assert_eq!(outcome.exit, 8);
    let error = outcome.error.unwrap();
    assert_eq!(error.code, "snapshot_required");
    assert!(
        error.message.contains("without --continuation"),
        "{}",
        error.message
    );
    assert!(
        error
            .message
            .contains("whalerein session history session-1"),
        "{}",
        error.message
    );
}

#[test]
fn a_stale_exact_reference_points_at_a_refresh_without_resubmission() {
    let command = Command::History {
        session: "session-1".into(),
        cache: false,
        continuation: None,
        message: Some("stale".into()),
        max_messages: None,
        max_bytes: None,
    };
    let outcome = core_error_outcome(
        &command,
        whalerein_core::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
            message: "stale".into(),
        },
    );
    let message = outcome.error.unwrap().message;
    assert!(message.contains("refresh history"), "{message}");
    assert!(message.contains("Do not resend"), "{message}");
}
#[test]
fn download_progress_is_bounded_and_keeps_json_structured() {
    let mut json = DownloadProgressRenderer::new(true);
    let mut lines = Vec::new();
    for part in 0..=(100 * 1024 * 1024 / 4096) {
        let received = part * 4096;
        if let Some(line) = json.report(DownloadProgress {
            received,
            total: 100 * 1024 * 1024,
        }) {
            lines.push(line);
        }
    }
    // The commit notification repeats the final count and must not add a line.
    assert!(json
        .report(DownloadProgress {
            received: 100 * 1024 * 1024,
            total: 100 * 1024 * 1024,
        })
        .is_none());
    assert!(lines.len() <= 12, "{}", lines.len());
    let first: Value = serde_json::from_str(lines.first().unwrap()).unwrap();
    assert_eq!(first["event"], "download_progress");
    assert_eq!(first["received"], 0);
    assert_eq!(first["total"], 100 * 1024 * 1024);
    let last: Value = serde_json::from_str(lines.last().unwrap()).unwrap();
    assert_eq!(last["received"], 100 * 1024 * 1024);
    assert!(lines.iter().all(|line| line.ends_with('\n')));

    let mut human = DownloadProgressRenderer::new(false);
    let start = human
        .report(DownloadProgress {
            received: 0,
            total: 3,
        })
        .unwrap();
    assert_eq!(start, "Progress: 0/3 bytes (0%)\n");
    let done = human
        .report(DownloadProgress {
            received: 3,
            total: 3,
        })
        .unwrap();
    assert_eq!(done, "Progress: 3/3 bytes (100%)\n");
    assert!(human
        .report(DownloadProgress {
            received: 3,
            total: 3,
        })
        .is_none());
}

#[test]
fn empty_download_progress_declares_one_event() {
    let mut human = DownloadProgressRenderer::new(false);
    assert_eq!(
        human
            .report(DownloadProgress {
                received: 0,
                total: 0
            })
            .unwrap(),
        "Progress: 0/0 bytes (complete)\n"
    );
    assert!(human
        .report(DownloadProgress {
            received: 0,
            total: 0
        })
        .is_none());
}

#[test]
fn download_failure_guidance_names_recovery_and_preserved_data() {
    let cases = [
        ("conflict", "existing file was preserved", "--force"),
        ("timeout", "fresh transfer", "session history session-1"),
        (
            "invalid_argument",
            "attachment file name is not safe",
            "--name",
        ),
        (
            "internal",
            "attachment destination has no free space",
            "no free space",
        ),
        (
            "payload_digest_mismatch",
            "integrity verification failed",
            "corrupt",
        ),
        (
            "unsupported_capability",
            "cannot read attachments",
            "Upgrade",
        ),
        ("rate_limited", "budget is exhausted", "Wait"),
        ("cancelled", "no completed file", "fresh transfer"),
    ];
    for (code, detail, expected) in cases {
        let message = download_failure_message(detail, code, "session-1");
        assert!(
            message.contains(expected),
            "{code}: expected {expected:?} in {message:?}"
        );
        assert!(!message.contains("/tmp/private"), "{code}: {message}");
    }
    let destination = download_failure_message(
        "attachment destination does not exist",
        "invalid_argument",
        "s",
    );
    assert!(destination.contains("--to <DIR>"), "{destination}");
    let unauthorized = download_failure_message("unauthorized", "unauthorized", "s");
    assert!(unauthorized.contains("whalerein status"), "{unauthorized}");
}

#[test]
fn an_unnamed_attachment_displays_and_saves_under_a_media_derived_name() {
    let attachment = content_block::AttachmentContent {
        media_type: "image/png".into(),
        name: String::new(),
        size: 3,
        available: true,
        attachment_ref: "ref-1".into(),
        cache_key: String::new(),
        width: 0,
        height: 0,
    };
    assert!(render_attachment(&attachment).contains("attachment.png"));
    let key = SessionKey::new("host-1", "session-1").unwrap();
    let rows = render_attachment_rows(&key, &[attachment]);
    assert!(rows.contains("Attachment: attachment.png"), "{rows}");
    assert!(rows.contains("Save:"), "{rows}");
}

#[test]
fn long_tool_results_are_bounded_unless_full_output_is_requested() {
    let text = "x".repeat(TOOL_RESULT_DISPLAY_BYTES + 100);
    let activity = ToolActivity {
        id: whalerein_core::conversation::ToolActivityId {
            call_id: "c".into(),
        },
        name: "Read".into(),
        summary: None,
        order: 1,
        state: whalerein_core::conversation::ToolState::Succeeded,
        stages: vec![whalerein_core::conversation::ToolStage::Settlement],
        progress: None,
        failure_code: None,
        result: vec![ToolResultPart::Text(text.clone())],
        outcome: whalerein_core::conversation::ToolOutcome::Succeeded,
        attempt: None,
        call_missing: false,
        questions: Vec::new(),
    };
    set_full_tool_output(false);
    let bounded = render_tool_activity(&activity);
    assert!(bounded.contains("bytes hidden"), "{bounded}");
    assert!(
        !bounded.contains(&text),
        "bounded output must not contain the full result"
    );
    set_full_tool_output(true);
    let complete = render_tool_activity(&activity);
    assert!(complete.contains(&text));
    set_full_tool_output(false);
}

#[test]
fn duplicate_attachment_names_get_distinct_saves_and_unavailable_rows_explain() {
    let key = SessionKey::new("host-1", "session-1").unwrap();
    let first = content_block::AttachmentContent {
        media_type: "application/octet-stream".into(),
        name: "report.bin".into(),
        size: 4,
        available: true,
        attachment_ref: "ref-1".into(),
        cache_key: String::new(),
        width: 0,
        height: 0,
    };
    let mut second = first.clone();
    second.attachment_ref = "ref-2".into();
    let unavailable = content_block::AttachmentContent {
        media_type: "application/octet-stream".into(),
        name: "gone.bin".into(),
        size: 4,
        available: false,
        attachment_ref: "ref-3".into(),
        cache_key: String::new(),
        width: 0,
        height: 0,
    };
    let rows = render_attachment_rows(&key, &[first.clone(), second, unavailable]);
    assert!(rows.contains("--name attachment-2.bin"), "{rows}");
    assert!(rows.contains("did not expose readable bytes"), "{rows}");
    let values = attachments_json(&key, &[first]);
    assert!(values[0]["save_command"]
        .as_str()
        .unwrap()
        .contains("session download"));
    let large = content_block::AttachmentContent {
        media_type: "image/png".into(),
        name: "huge.png".into(),
        size: 40 * 1024 * 1024,
        available: true,
        attachment_ref: "ref-4".into(),
        cache_key: String::new(),
        width: 0,
        height: 0,
    };
    let rows = render_attachment_rows(&key, &[large]);
    assert!(rows.contains("Large image"), "{rows}");
}

#[test]
fn generated_attachment_names_avoid_source_names_and_case_only_collisions() {
    let attachment =
        |name: &str, media_type: &str, reference: &str| content_block::AttachmentContent {
            media_type: media_type.into(),
            name: name.into(),
            size: 4,
            available: true,
            attachment_ref: reference.into(),
            cache_key: String::new(),
            width: 0,
            height: 0,
        };
    let attachments = [
        // This source-suggested name already looks generated; a later duplicate
        // must not reuse it.
        attachment("attachment-3.png", "application/octet-stream", "ref-1"),
        attachment("shot.png", "application/octet-stream", "ref-2"),
        attachment("shot.png", "image/png", "ref-3"),
        // Case-only duplicate on a default case-insensitive filesystem.
        attachment("SHOT.PNG", "image/png", "ref-4"),
        // A later source name must be reserved against earlier generated names.
        attachment("attachment-5.png", "image/png", "ref-5"),
    ];
    let overrides = attachment_name_overrides(&attachments);
    assert_eq!(overrides[0], None);
    assert_eq!(overrides[1], None);
    assert_eq!(overrides[2].as_deref(), Some("attachment-4.png"));
    assert_eq!(overrides[3].as_deref(), Some("attachment-6.png"));
    assert_eq!(overrides[4], None);
}
