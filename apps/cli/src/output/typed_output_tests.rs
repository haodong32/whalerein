use super::*;
use whalerein_core::conversation::{AttemptRef, ConversationMessage, MessageRole};

fn attempt() -> AttemptRef {
    AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    }
}
fn message() -> ConversationMessage {
    ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![],
        authored_at_unix_ms: 1,
        delivery_id: None,
    }
}
fn text_preview(text: &str, replace: bool) -> ViewUpdate {
    ViewUpdate::Preview {
        attempt: attempt(),
        block_id: "text".into(),
        kind: BlockKind::Text,
        text: text.into(),
        replace,
        incomplete: false,
    }
}
fn reasoning_preview(text: &str) -> ViewUpdate {
    ViewUpdate::Preview {
        attempt: attempt(),
        block_id: "reasoning".into(),
        kind: BlockKind::Reasoning,
        text: text.into(),
        replace: false,
        incomplete: false,
    }
}
fn reasoning_message() -> ConversationMessage {
    use whalerein_core::conversation::content_block::{Content, ReasoningContent, TextContent};
    use whalerein_core::conversation::ContentBlock;
    ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "reasoning".into(),
                content: Some(Content::Reasoning(ReasoningContent {
                    text: "private chain".into(),
                })),
            },
            ContentBlock {
                block_id: "text".into(),
                content: Some(Content::Text(TextContent {
                    text: "answer".into(),
                })),
            },
        ],
        authored_at_unix_ms: 1,
        delivery_id: None,
    }
}

#[test]
fn agent_list_displays_the_stable_id_alongside_the_name() {
    let agent = whalerein_core::api::SourceInstance::from(whalerein_proto::SourceInstance {
        agent_id: "agent-stable".into(),
        name: "DSH · web".into(),
        product: "dsh".into(),
        status: "ready".into(),
        sessions: 4,
        clients: 2,
        ..Default::default()
    });

    assert_eq!(
        render_agents("host-1", &[agent]),
        "Host: host-1\nNAME\tPRODUCT\tSTATUS\tSESSIONS\tCLIENTS\tAGENT ID\nDSH · web\tdsh\tready\t4\t2\tagent-stable\n"
    );
}

#[test]
fn human_output_uses_core_prefix_decisions_and_closes_provisional_lines() {
    let mut renderer = TailRenderer::default();
    let preview = text_preview("x", false);
    assert_eq!(renderer.render(&preview), "[preview: answer] x");
    assert!(is_tail_output(&preview, false));
    assert_eq!(
        renderer.render(&ViewUpdate::Message {
            message: message(),
            origin: Some(attempt()),
            preview_prefix: Some(PreviewPrefix::default())
        }),
        "\n[committed: ASSISTANT]\n"
    );
    assert!(renderer.finish_line().is_empty());
    renderer.render(&preview);
    assert_eq!(renderer.render(&ViewUpdate::Reset), "\n");
    assert!(!is_tail_output(&ViewUpdate::Reset, false));
    renderer.render(&preview);
    assert_eq!(
        renderer.render(&ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Abandoned
        }),
        "\n[attempt abandoned]\n"
    );
    assert!(renderer
        .render(&ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Committed
        })
        .is_empty());
    renderer.render(&preview);
    let mut reset = preview.clone();
    if let ViewUpdate::Preview { replace, .. } = &mut reset {
        *replace = true
    }
    assert_eq!(renderer.render(&reset), "\n[snapshot: answer] x\n");
    assert!(renderer.finish_line().is_empty());
    assert!(renderer
        .render(&ViewUpdate::Message {
            message: message(),
            origin: None,
            preview_prefix: None
        })
        .contains("ASSISTANT"));
}

#[test]
fn identical_snapshot_is_labeled_as_a_separate_observation() {
    let mut renderer = TailRenderer::new(true);
    assert_eq!(
        renderer.render(&reasoning_preview("hello")),
        "[preview: reasoning] hello"
    );
    let mut reset = reasoning_preview("hello");
    if let ViewUpdate::Preview { replace, .. } = &mut reset {
        *replace = true;
    }
    assert_eq!(renderer.render(&reset), "\n[snapshot: reasoning] hello\n");
    assert!(renderer.finish_line().is_empty());
}

#[test]
fn preview_and_snapshots_are_labeled_after_a_block_change() {
    let mut renderer = TailRenderer::new(true);
    let mut reasoning_end = reasoning_preview("private chain");
    if let ViewUpdate::Preview { replace, .. } = &mut reasoning_end {
        *replace = true;
    }
    let output = [
        renderer.render(&reasoning_preview("private chain")),
        renderer.render(&text_preview("answer", false)),
        renderer.render(&reasoning_end),
        renderer.render(&text_preview("answer", true)),
        renderer.render(&ViewUpdate::Message {
            message: reasoning_message(),
            origin: Some(attempt()),
            preview_prefix: Some(PreviewPrefix {
                text_bytes: "answer".len(),
                reasoning_bytes: "private chain".len(),
            }),
        }),
        renderer.finish_line(),
    ]
    .concat();
    assert_eq!(
        output,
        concat!(
            "[preview: reasoning] private chain\n",
            "[preview: answer] answer\n",
            "[snapshot: reasoning] private chain\n",
            "[snapshot: answer] answer\n",
            "[committed: ASSISTANT]\n",
        )
    );
}

#[test]
fn equal_final_text_from_distinct_blocks_or_replies_is_rendered() {
    let mut renderer = TailRenderer::default();
    let mut preview = text_preview("hello", true);
    assert_eq!(renderer.render(&preview), "[snapshot: answer] hello\n");
    assert_eq!(renderer.render(&preview), "[snapshot: answer] hello\n");

    let ViewUpdate::Preview { block_id, .. } = &mut preview else {
        unreachable!()
    };
    *block_id = "second-block".into();
    assert_eq!(renderer.render(&preview), "[snapshot: answer] hello\n");

    let ViewUpdate::Preview { attempt, .. } = &mut preview else {
        unreachable!()
    };
    attempt.attempt_id = "next-reply".into();
    assert_eq!(renderer.render(&preview), "[snapshot: answer] hello\n");

    let ViewUpdate::Preview { attempt, .. } = &mut preview else {
        unreachable!()
    };
    attempt.live_epoch = "new-epoch".into();
    assert_eq!(renderer.render(&preview), "[snapshot: answer] hello\n");
}

#[test]
fn equal_streaming_deltas_are_both_rendered() {
    let mut renderer = TailRenderer::default();
    let delta = text_preview("hello ", false);
    assert_eq!(renderer.render(&delta), "[preview: answer] hello ");
    assert_eq!(renderer.render(&delta), "hello ");
    assert_eq!(
        renderer.render(&text_preview("hello hello ", true)),
        "\n[snapshot: answer] hello hello \n"
    );
}

#[test]
fn a_final_reset_can_extend_a_previously_displayed_block() {
    let mut renderer = TailRenderer::new(true);
    assert_eq!(
        renderer.render(&reasoning_preview("partial")),
        "[preview: reasoning] partial"
    );
    assert_eq!(
        renderer.render(&text_preview("answer", false)),
        "\n[preview: answer] answer"
    );
    let mut completed = reasoning_preview("partial plus");
    if let ViewUpdate::Preview { replace, .. } = &mut completed {
        *replace = true;
    }
    assert_eq!(
        renderer.render(&completed),
        "\n[snapshot: reasoning] partial plus\n"
    );
    assert_eq!(
        renderer.render(&text_preview("answer", true)),
        "[snapshot: answer] answer\n"
    );
}

#[test]
fn a_snapshot_displays_the_complete_block_when_it_extends_the_preview() {
    let mut renderer = TailRenderer::new(true);
    assert_eq!(
        renderer.render(&reasoning_preview("hello")),
        "[preview: reasoning] hello"
    );
    let mut reset = reasoning_preview("hello world");
    if let ViewUpdate::Preview { replace, .. } = &mut reset {
        *replace = true;
    }
    assert_eq!(
        renderer.render(&reset),
        "\n[snapshot: reasoning] hello world\n"
    );
    assert!(renderer.finish_line().is_empty());
}

#[test]
fn changed_reset_reprints_the_authoritative_block() {
    let mut renderer = TailRenderer::new(true);
    assert_eq!(
        renderer.render(&reasoning_preview("old")),
        "[preview: reasoning] old"
    );
    let mut reset = reasoning_preview("new");
    if let ViewUpdate::Preview { replace, .. } = &mut reset {
        *replace = true;
    }
    assert_eq!(renderer.render(&reset), "\n[snapshot: reasoning] new\n");
    assert!(renderer.finish_line().is_empty());
}

#[test]
fn reasoning_is_hidden_by_default_and_shown_only_on_request() {
    let mut hidden = TailRenderer::default();
    assert_eq!(hidden.render(&reasoning_preview("private")), "");
    assert!(!is_tail_output(&reasoning_preview("private"), false));
    assert!(is_tail_output(&reasoning_preview("private"), true));
    let mut shown = TailRenderer::new(true);
    assert_eq!(
        shown.render(&reasoning_preview("private")),
        "[preview: reasoning] private"
    );
    assert_eq!(
        shown.render(&text_preview("answer", false)),
        "\n[preview: answer] answer"
    );
    // Hidden reasoning must not terminate or join a visible line.
    let mut hidden = TailRenderer::default();
    assert_eq!(
        hidden.render(&text_preview("one", false)),
        "[preview: answer] one"
    );
    assert_eq!(hidden.render(&reasoning_preview("secret")), "");
    assert_eq!(hidden.render(&text_preview("two", false)), "two");
}

#[test]
fn hidden_reasoning_does_not_leak_into_default_json() {
    let mut hidden = TailRenderer::default();
    assert!(tail_event_json(&reasoning_preview("secret"), false).is_none());
    assert!(hidden.render(&reasoning_preview("secret")).is_empty());
    let value = tail_event_json(&reasoning_preview("secret"), true).unwrap();
    assert_eq!(value["data"]["event"]["kind"], "REASONING");
    assert_eq!(value["data"]["event"]["text"], "secret");

    let hidden_message = tail_event_json(
        &ViewUpdate::Message {
            message: reasoning_message(),
            origin: None,
            preview_prefix: None,
        },
        false,
    )
    .unwrap();
    let text = serde_json::to_string(&hidden_message).unwrap();
    assert!(!text.contains("private chain"), "{text}");
    assert!(text.contains("answer"), "{text}");
    let shown_message = tail_event_json(
        &ViewUpdate::Message {
            message: reasoning_message(),
            origin: None,
            preview_prefix: None,
        },
        true,
    )
    .unwrap();
    assert_eq!(
        shown_message["data"]["event"]["blocks"][0]["type"],
        "reasoning"
    );
    assert_eq!(
        shown_message["data"]["event"]["blocks"][0]["text"],
        "private chain"
    );
}

#[test]
fn a_hidden_reasoning_only_message_does_not_satisfy_once() {
    use whalerein_core::conversation::content_block::{Content, ReasoningContent};
    use whalerein_core::conversation::ContentBlock;
    let update = ViewUpdate::Message {
        message: ConversationMessage {
            message_id: "m".into(),
            role: MessageRole::Assistant,
            blocks: vec![ContentBlock {
                block_id: "reasoning".into(),
                content: Some(Content::Reasoning(ReasoningContent {
                    text: "private".into(),
                })),
            }],
            authored_at_unix_ms: 1,
            delivery_id: None,
        },
        origin: None,
        preview_prefix: None,
    };
    assert!(!is_tail_output(&update, false));
    assert!(is_tail_output(&update, true));
}

#[test]
fn the_reasoning_prefix_never_offsets_answer_text() {
    use whalerein_core::conversation::content_block::{Content, ReasoningContent, TextContent};
    use whalerein_core::conversation::ContentBlock;
    let message = ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "reasoning".into(),
                content: Some(Content::Reasoning(ReasoningContent { text: "abc".into() })),
            },
            ContentBlock {
                block_id: "text".into(),
                content: Some(Content::Text(TextContent { text: "xyz".into() })),
            },
        ],
        ..Default::default()
    };
    let prefix = PreviewPrefix {
        text_bytes: 2,
        reasoning_bytes: 0,
    };
    let out = render_message_blocks(&message, Some(prefix), true);
    assert_eq!(out, "[reasoning] abc\nz", "{out}");
    let previewed = PreviewPrefix {
        text_bytes: 0,
        reasoning_bytes: 1,
    };
    let out = render_message_blocks(&message, Some(previewed), true);
    assert_eq!(out, "bc\nxyz", "{out}");
    let out = render_message_blocks(&message, Some(prefix), false);
    assert_eq!(out, "z", "{out}");
}

#[test]
fn an_unmatched_preview_prefix_closes_the_line_before_the_committed_message() {
    use whalerein_core::conversation::content_block::{Content, ReasoningContent, TextContent};
    use whalerein_core::conversation::ContentBlock;
    let mut renderer = TailRenderer::default();
    assert_eq!(
        renderer.render(&text_preview("provisional", false)),
        "[preview: answer] provisional"
    );
    let message = ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "reasoning".into(),
                content: Some(Content::Reasoning(ReasoningContent {
                    text: "private".into(),
                })),
            },
            ContentBlock {
                block_id: "text".into(),
                content: Some(Content::Text(TextContent {
                    text: "answer".into(),
                })),
            },
        ],
        ..Default::default()
    };
    let out = renderer.render(&ViewUpdate::Message {
        message,
        origin: Some(attempt()),
        preview_prefix: Some(PreviewPrefix::default()),
    });
    assert_eq!(out, "\n[committed: ASSISTANT] answer\n", "{out}");
    assert!(!out.contains("provisionalanswer"), "{out}");
}

#[test]
fn human_tail_renders_blocks_in_source_order_with_typed_activity_and_notices() {
    use whalerein_core::conversation::content_block::{
        AttachmentContent, Content, NoticeContent, TextContent,
    };
    use whalerein_core::conversation::{
        ContentBlock, NoticeCategory, NoticeState, ToolActivity, ToolActivityId, ToolOutcome,
        ToolResultPart, ToolStage, ToolState,
    };
    let activity = ToolActivity {
        id: ToolActivityId {
            call_id: "c".into(),
        },
        name: "Read".into(),
        summary: Some("src/main.rs".into()),
        order: 1,
        state: ToolState::Succeeded,
        stages: vec![ToolStage::Preparation, ToolStage::Settlement],
        progress: None,
        failure_code: None,
        result: vec![ToolResultPart::Text("done".into())],
        outcome: ToolOutcome::Succeeded,
        attempt: Some(attempt()),
        call_missing: false,
        questions: Vec::new(),
    };
    let message = ConversationMessage {
        message_id: "m".into(),
        role: MessageRole::Assistant,
        blocks: vec![
            ContentBlock {
                block_id: "text".into(),
                content: Some(Content::Text(TextContent {
                    text: "hello".into(),
                })),
            },
            ContentBlock {
                block_id: "call".into(),
                content: Some(Content::ToolActivity(activity)),
            },
            ContentBlock {
                block_id: "file".into(),
                content: Some(Content::Attachment(AttachmentContent {
                    media_type: "image/png".into(),
                    name: "shot.png".into(),
                    size: 42,
                    available: true,
                    attachment_ref: "ref-1".into(),
                    cache_key: String::new(),
                    width: 0,
                    height: 0,
                })),
            },
            ContentBlock {
                block_id: "notice".into(),
                content: Some(Content::Notice(NoticeContent {
                    category: NoticeCategory::Retry,
                    state: NoticeState::Started,
                    summary: Some("source resumed".into()),
                })),
            },
        ],
        ..Default::default()
    };
    let mut renderer = TailRenderer::default();
    let out = renderer.render(&ViewUpdate::Message {
        message,
        origin: None,
        preview_prefix: None,
    });
    let positions = [
        out.find("hello").unwrap(),
        out.find("[tool Read succeeded] src/main.rs").unwrap(),
        out.find("[tool result] done").unwrap(),
        out.find("[attachment shot.png").unwrap(),
        out.find("[notice retry/started] source resumed").unwrap(),
    ];
    assert!(
        positions.windows(2).all(|pair| pair[0] < pair[1]),
        "blocks must keep source order: {out}"
    );
    assert_eq!(out.matches("hello").count(), 1, "{out}");
}

#[test]
fn human_tail_surfaces_an_interrupted_attempt_as_visible_output() {
    let mut renderer = TailRenderer::default();
    let interrupted = ViewUpdate::AttemptEnded {
        attempt: attempt(),
        outcome: AttemptOutcome::Interrupted,
    };
    assert!(is_tail_output(&interrupted, false));
    assert_eq!(renderer.render(&interrupted), "[attempt interrupted]\n");
    // A committed attempt is described by its Message, not a synthetic line.
    assert!(!is_tail_output(
        &ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Committed,
        },
        false
    ));
}

#[test]
fn human_tail_prints_state_transitions_including_input_required() {
    use whalerein_core::conversation::{Approval, ApprovalState, RunPhase, SessionState};
    let mut renderer = TailRenderer::default();
    let mut state = SessionState {
        run_phase: RunPhase::Running,
        ..Default::default()
    };
    assert!(renderer
        .render(&ViewUpdate::State(state.clone()))
        .contains("[state] running"));
    state.run_phase = RunPhase::Stopping;
    assert!(renderer
        .render(&ViewUpdate::State(state.clone()))
        .contains("[state] stopping"));
    state.run_phase = RunPhase::Idle;
    state.approvals = vec![Approval {
        approval_id: "a".into(),
        tool_name: "Write".into(),
        state: ApprovalState::Pending,
        ..Default::default()
    }];
    let rendered = renderer.render(&ViewUpdate::State(state));
    assert!(rendered.contains("[state] idle"), "{rendered}");
    assert!(
        rendered.contains("input-required: approval for Write"),
        "{rendered}"
    );
}

#[test]
fn json_view_preserves_correlation_and_typed_preview_fields() {
    let preview = ViewUpdate::Preview {
        attempt: attempt(),
        block_id: "text".into(),
        kind: BlockKind::Text,
        text: "x".into(),
        replace: false,
        incomplete: true,
    };
    let value = tail_event_json(&preview, false).unwrap();
    assert_eq!(value["data"]["event"]["type"], "preview");
    assert_eq!(value["data"]["event"]["kind"], "TEXT");
    assert!(value["data"]["event"]["incomplete"].as_bool().unwrap());
    let value = tail_event_json(
        &ViewUpdate::Message {
            message: message(),
            origin: Some(attempt()),
            preview_prefix: None,
        },
        false,
    )
    .unwrap();
    assert_eq!(value["data"]["event"]["origin"]["attempt_id"], "a");
    assert!(value["data"]["event"].get("data_json").is_none());
    let ended = tail_event_json(
        &ViewUpdate::AttemptEnded {
            attempt: attempt(),
            outcome: AttemptOutcome::Committed,
        },
        false,
    )
    .unwrap();
    assert_eq!(ended["data"]["event"]["outcome"], "COMMITTED");
}

#[test]
fn state_reset_and_empty_preview_do_not_satisfy_visible_tail_output() {
    let mut renderer = TailRenderer::default();
    let state = ViewUpdate::State(Default::default());
    let rendered = renderer.render(&state);
    assert!(rendered.contains("[state]"), "{rendered}");
    assert_eq!(
        renderer.render(&state),
        "",
        "identical states are deduplicated"
    );
    assert!(!is_tail_output(&state, false));
    assert_eq!(
        tail_event_json(&state, false).unwrap()["data"]["event"]["type"],
        "state"
    );
    assert_eq!(
        tail_event_json(&ViewUpdate::Reset, false).unwrap()["data"]["event"]["type"],
        "reset"
    );
    assert!(!is_tail_output(&text_preview("", false), false));
}

#[test]
fn pairing_and_approval_formatting_reveal_only_the_requested_public_details() {
    let pair = whalerein_core::api::PairingOutcome {
        operation_id: None,
        host_id: "h".into(),
        device_id: "d".into(),
        fingerprint: "fixture".into(),
        access_url: "https://example.test".into(),
        host_grant_id: Some("grant-fixture".into()),
    };
    assert_eq!(
        render_pair(&pair),
        "Paired host h as device d\nFingerprint: fixture\n"
    );
    assert!(!render_pair(&pair).contains(&pair.access_url));
    assert!(!render_pair(&pair).contains("grant-fixture"));
    assert_eq!(render_approvals(&[], "host-1"), "No pending approvals.\n");
}
