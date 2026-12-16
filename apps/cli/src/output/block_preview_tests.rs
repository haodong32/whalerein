use super::*;
use whalerein_core::conversation::content_block::{Content, TextContent};
use whalerein_core::conversation::{
    AttemptRef, ContentBlock, ConversationMessage, MessageRole, ToolActivity, ToolActivityId,
    ToolOutcome, ToolState,
};

fn attempt() -> AttemptRef {
    AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    }
}
fn preview(block: &str, text: &str, replace: bool) -> ViewUpdate {
    ViewUpdate::Preview {
        attempt: attempt(),
        block_id: block.into(),
        kind: BlockKind::Text,
        text: text.into(),
        replace,
        incomplete: false,
    }
}

#[test]
fn a_block_reset_reprints_only_its_block_and_the_commit_skips_delivered_text() {
    let mut renderer = TailRenderer::default();
    assert_eq!(
        renderer.render(&preview("a", "one", false)),
        "[preview: answer] one"
    );
    assert_eq!(
        renderer.render(&preview("b", "two", false)),
        "\n[preview: answer] two"
    );
    // The reset replaces block b only; block a is untouched.
    assert_eq!(
        renderer.render(&preview("b", "TWO", true)),
        "\n[snapshot: answer] TWO\n"
    );
    let message = ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "a".into(),
                content: Some(Content::Text(TextContent { text: "one".into() })),
            },
            ContentBlock {
                block_id: "b".into(),
                content: Some(Content::Text(TextContent { text: "TWO".into() })),
            },
            ContentBlock {
                block_id: "tool".into(),
                content: Some(Content::ToolActivity(ToolActivity {
                    id: ToolActivityId {
                        call_id: "c".into(),
                    },
                    name: "Read".into(),
                    summary: Some("file".into()),
                    order: 1,
                    state: ToolState::Succeeded,
                    stages: vec![],
                    progress: None,
                    failure_code: None,
                    result: vec![],
                    outcome: ToolOutcome::Succeeded,
                    attempt: None,
                    call_missing: false,
                    questions: Vec::new(),
                })),
            },
        ],
        ..Default::default()
    };
    let out = renderer.render(&ViewUpdate::Message {
        message,
        origin: Some(attempt()),
        preview_prefix: Some(PreviewPrefix {
            text_bytes: 6,
            reasoning_bytes: 0,
        }),
    });
    assert!(!out.contains("one"), "delivered text was reprinted: {out}");
    assert!(!out.contains("TWO"), "delivered text was reprinted: {out}");
    assert!(out.contains("[tool Read succeeded] file"), "{out}");
}
