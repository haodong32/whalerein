use super::*;
use whalerein_core::conversation::{ApprovalState, ConversationMessage, MessageRole};

#[test]
fn json_formats_every_declared_content_family_without_native_payloads() {
    use content_block::{Content, ReasoningContent};
    use whalerein_core::conversation::{
        NoticeCategory, NoticeState, ToolActivity, ToolActivityId, ToolOutcome, ToolState,
    };
    let mut message = ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        ..Default::default()
    };
    for content in [
        Some(Content::Text(Default::default())),
        Some(Content::ToolActivity(ToolActivity {
            id: ToolActivityId {
                call_id: "c".into(),
            },
            name: "Read".into(),
            summary: None,
            order: 1,
            state: ToolState::Running,
            stages: vec![],
            progress: None,
            failure_code: None,
            result: vec![],
            outcome: ToolOutcome::Unspecified,
            attempt: None,
            call_missing: false,
            questions: Vec::new(),
        })),
        Some(Content::Notice(Default::default())),
        Some(Content::Attachment(Default::default())),
        Some(Content::Reasoning(ReasoningContent {
            text: "private".into(),
        })),
        None,
    ] {
        message.blocks.push(Default::default());
        let id = message.blocks.len().to_string();
        let block = message.blocks.last_mut().unwrap();
        block.block_id = id;
        block.content = content;
    }
    let value = tail_event_json(
        &ViewUpdate::Message {
            message,
            origin: None,
            preview_prefix: None,
        },
        false,
    )
    .unwrap();
    // Hidden reasoning is omitted rather than represented as a block.
    assert_eq!(
        value["data"]["event"]["blocks"].as_array().unwrap().len(),
        5
    );
    assert_eq!(value["data"]["event"]["blocks"][1]["type"], "tool_activity");
    // Notice defaults carry explicit categories rather than free text.
    let _ = (
        NoticeCategory::Retry,
        NoticeState::Started,
        ToolOutcome::Succeeded,
    );
}

#[test]
fn state_json_carries_approval_digest_version_and_typed_status() {
    let mut state = whalerein_core::conversation::ViewUpdate::State(Default::default());
    if let ViewUpdate::State(s) = &mut state {
        s.approvals.push(Default::default());
        let a = s.approvals.last_mut().unwrap();
        a.approval_id = "a".into();
        a.digest = vec![1; 32];
        a.version = 3;
        a.state = ApprovalState::Pending;
        s.run_phase = RunPhase::Idle;
        s.projection_id = "projection-1".into();
    }
    let value = tail_event_json(&state, false).unwrap();
    assert_eq!(value["data"]["event"]["run_phase"], "IDLE");
    assert_eq!(value["data"]["event"]["projection_id"], "projection-1");
    assert_eq!(
        value["data"]["event"]["approvals"][0]["state"],
        "APPROVAL_STATE_PENDING"
    );
    assert_eq!(value["data"]["event"]["approvals"][0]["approval_id"], "a");
    assert_eq!(value["data"]["event"]["approvals"][0]["version"], 3);
    assert_eq!(
        value["data"]["event"]["approvals"][0]["digest"],
        "01".repeat(32)
    );
    let approval = whalerein_core::api::ApprovalInfo {
        approval_id: "a".into(),
        session_id: "s".into(),
        tool_name: "fixture".into(),
        call_id: "c".into(),
        reason: "review".into(),
        digest: vec![1; 32],
        version: 3,
        expires_at_unix_ms: 9,
        state: "Pending".into(),
        decision: "Unspecified".into(),
        instance_id: String::new(),
        review_action: "Change one file".into(),
        review_target: "Sources/App.swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: "complete".into(),
    };
    let text = render_approvals(&[approval], "host-1");
    assert!(text.contains("a  fixture  review"), "{text}");
    assert!(text.contains("target: Sources/App.swift"), "{text}");
    assert!(text.contains("approval approve a --host host-1"), "{text}");
}
