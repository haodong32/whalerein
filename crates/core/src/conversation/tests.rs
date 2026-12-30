use super::*;
use whalerein_proto::BlockKind as WireBlockKind;
use whalerein_proto::{
    content_block as wire_content_block, live_frame::Payload, tool_result_part as wire_part,
    AttemptEnded, AttemptOutcome as WireAttemptOutcome, AttemptStarted,
    ContentBlock as WireContentBlock, ConversationMessage as WireConversationMessage,
    LiveBlockDelta, LiveBlockReset, MessageRole as WireMessageRole,
    NoticeCategory as WireNoticeCategory, NoticeContent as WireNoticeContent,
    NoticeState as WireNoticeState, ReasoningContent as WireReasoningContent,
    TextContent as WireTextContent, ToolActivity as WireToolActivity,
    ToolOutcome as WireToolOutcome, ToolResultPart as WireToolResultPart,
    ToolStage as WireToolStage,
};
fn frame(seq: u64, payload: Payload) -> LiveFrame {
    LiveFrame {
        attempt: Some(whalerein_proto::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "a".into(),
        }),
        block_id: "text".into(),
        first_seq: seq,
        last_seq: seq,
        payload: Some(payload),
    }
}
fn delta(seq: u64, kind: whalerein_proto::BlockKind, text: &str) -> LiveFrame {
    frame(
        seq,
        Payload::Delta(LiveBlockDelta {
            kind: kind as i32,
            text: text.into(),
        }),
    )
}
fn reset(seq: u64, kind: whalerein_proto::BlockKind, text: &str) -> LiveFrame {
    frame(
        seq,
        Payload::Reset(LiveBlockReset {
            kind: kind as i32,
            text: text.into(),
        }),
    )
}
fn text_block(id: &str, text: &str) -> WireContentBlock {
    WireContentBlock {
        block_id: id.into(),
        content: Some(wire_content_block::Content::Text(WireTextContent {
            text: text.into(),
        })),
    }
}
fn reasoning_block(id: &str, text: &str) -> WireContentBlock {
    WireContentBlock {
        block_id: id.into(),
        content: Some(wire_content_block::Content::Reasoning(
            WireReasoningContent { text: text.into() },
        )),
    }
}
fn message() -> MessageUpsert {
    MessageUpsert {
        message: Some(WireConversationMessage {
            message_id: "m".into(),
            role: WireMessageRole::Assistant as i32,
            blocks: vec![text_block("text", "xy")],
            ..Default::default()
        }),
        origin: frame(1, Payload::Started(AttemptStarted {})).attempt,
    }
}
fn activity(
    call_id: &str,
    stages: &[WireToolStage],
    outcome: WireToolOutcome,
    name: &str,
) -> WireToolActivity {
    WireToolActivity {
        call_id: call_id.into(),
        stages: stages.iter().map(|stage| *stage as i32).collect(),
        name: name.into(),
        outcome: outcome as i32,
        ..Default::default()
    }
}
fn tool_block(id: &str, activity: WireToolActivity) -> WireContentBlock {
    WireContentBlock {
        block_id: id.into(),
        content: Some(wire_content_block::Content::ToolActivity(activity)),
    }
}
fn committed(id: &str, blocks: Vec<WireContentBlock>) -> MessageUpsert {
    MessageUpsert {
        message: Some(WireConversationMessage {
            message_id: id.into(),
            role: WireMessageRole::Assistant as i32,
            blocks,
            ..Default::default()
        }),
        origin: None,
    }
}

#[test]
fn wire_approval_review_facts_reach_the_conversation_projection() {
    use whalerein_proto::ApprovalReviewAvailability as Availability;

    let complete: Approval = whalerein_proto::Approval {
        approval_id: "a".into(),
        review_action: "Change [REDACTED] credential scope".into(),
        review_target: "Sources/[REDACTED].swift".into(),
        review_impact: "Replaces the selected file content.".into(),
        review_availability: Availability::ApprovalReviewComplete as i32,
        ..Default::default()
    }
    .into();
    assert_eq!(complete.review_action, "Change [REDACTED] credential scope");
    assert_eq!(complete.review_target, "Sources/[REDACTED].swift");
    assert_eq!(
        complete.review_impact,
        "Replaces the selected file content."
    );
    assert_eq!(complete.review_availability, "complete");

    let absent: Approval = whalerein_proto::Approval::default().into();
    assert!(absent.review_action.is_empty());
    assert!(absent.review_target.is_empty());
    assert!(absent.review_impact.is_empty());
    assert_eq!(absent.review_availability, "unavailable");

    let unknown: Approval = whalerein_proto::Approval {
        review_availability: 99,
        ..Default::default()
    }
    .into();
    assert_eq!(unknown.review_availability, "unavailable");
}

#[test]
fn streamed_text_and_final_commit_share_one_bounded_reducer() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    let one = delta(2, WireBlockKind::Text, "x");
    assert!(matches!(
        state.live(&one).unwrap(),
        Some(ViewUpdate::Preview {
            incomplete: false,
            kind: BlockKind::Text,
            ..
        })
    ));
    assert!(state.live(&one).unwrap().is_none());
    let committed = message();
    let expected: ConversationMessage = committed.message.clone().unwrap().into();
    assert!(matches!(
        state.committed(&committed).unwrap(),
        ViewUpdate::Message {
            message,
            preview_prefix: Some(PreviewPrefix { text_bytes: 1, reasoning_bytes: 0 }),
            ..
        } if message == expected
    ));
    assert!(state
        .live(&delta(3, WireBlockKind::Text, "y"))
        .unwrap()
        .is_none());
    assert!(state.active.is_empty());
}

#[test]
fn interleaved_reasoning_and_text_keep_identity_and_settle_in_source_order() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    let mut reasoning = delta(2, WireBlockKind::Reasoning, "think ");
    reasoning.block_id = "r1".into();
    state.live(&reasoning).unwrap();
    let mut text = delta(3, WireBlockKind::Text, "answer ");
    text.block_id = "t1".into();
    state.live(&text).unwrap();
    let mut reasoning2 = delta(4, WireBlockKind::Reasoning, "more");
    reasoning2.block_id = "r2".into();
    state.live(&reasoning2).unwrap();
    let mut text2 = delta(5, WireBlockKind::Text, "done");
    text2.block_id = "t2".into();
    state.live(&text2).unwrap();
    let mut upsert = committed(
        "m",
        vec![
            reasoning_block("r1", "think "),
            text_block("t1", "answer "),
            reasoning_block("r2", "more"),
            text_block("t2", "done"),
        ],
    );
    upsert.origin = frame(1, Payload::Started(AttemptStarted {})).attempt;
    let update = state.committed(&upsert).unwrap();
    match update {
        ViewUpdate::Message {
            message,
            preview_prefix: Some(prefix),
            ..
        } => {
            assert_eq!(message.blocks.len(), 4);
            assert_eq!(prefix.text_bytes, 11);
            assert_eq!(prefix.reasoning_bytes, 10);
            assert_eq!(reasoning_text(&message), "think more");
            assert_eq!(message_text(&message), "answer done");
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn reasoning_disabled_model_produces_only_text_blocks() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state.live(&delta(2, WireBlockKind::Text, "plain")).unwrap();
    let mut upsert = committed("m", vec![text_block("t", "plain answer")]);
    upsert.origin = frame(1, Payload::Started(AttemptStarted {})).attempt;
    let ViewUpdate::Message { message, .. } = state.committed(&upsert).unwrap() else {
        panic!("expected message")
    };
    assert!(reasoning_text(&message).is_empty());
    assert!(message
        .blocks
        .iter()
        .all(|block| !matches!(block.content, Some(content_block::Content::Reasoning(_)))));
}

#[test]
fn kind_change_for_one_block_identity_is_rejected() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state.live(&delta(2, WireBlockKind::Text, "x")).unwrap();
    let error = state
        .live(&delta(3, WireBlockKind::Reasoning, "y"))
        .unwrap_err();
    assert!(matches!(error, CoreError::Security(_)));
    let mut invalid = delta(3, WireBlockKind::Text, "y");
    invalid.block_id.clear();
    assert!(state.live(&invalid).is_err());
    let mut unknown = delta(4, WireBlockKind::Unspecified, "y");
    unknown.payload = Some(Payload::Delta(LiveBlockDelta {
        kind: 0,
        text: "y".into(),
    }));
    assert!(state.live(&unknown).is_err());
}

#[test]
fn rejected_delta_does_not_consume_the_sequence_of_a_corrected_frame() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    let valid = delta(2, WireBlockKind::Text, "x");
    let mut invalid = valid.clone();
    invalid.block_id.clear();
    assert!(state.live(&invalid).is_err());
    assert!(matches!(
        state.live(&valid).unwrap(),
        Some(ViewUpdate::Preview { text, incomplete: false, .. }) if text == "x"
    ));
    assert!(matches!(
        state.committed(&message()).unwrap(),
        ViewUpdate::Message {
            preview_prefix: Some(PreviewPrefix { text_bytes: 1, .. }),
            ..
        }
    ));
}

#[test]
fn a_live_loss_marks_the_next_preview_incomplete() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    assert!(matches!(
        state.live(&delta(2, WireBlockKind::Text, "x")).unwrap(),
        Some(ViewUpdate::Preview {
            incomplete: false,
            ..
        })
    ));
    // A dropped live frame outside the sequence path marks the attempt
    // without failing the reducer; the next frame exposes the hole.
    state.mark_preview_incomplete();
    assert!(matches!(
        state.live(&delta(3, WireBlockKind::Text, "y")).unwrap(),
        Some(ViewUpdate::Preview {
            incomplete: true,
            ..
        })
    ));
}

#[test]
fn gaps_resets_and_commit_before_start_do_not_create_duplicate_authoritative_text() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state.committed(&message()).unwrap();
    assert!(state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap()
        .is_none());
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    assert!(matches!(
        state.live(&reset(3, WireBlockKind::Text, "x")).unwrap(),
        Some(ViewUpdate::Preview {
            replace: true,
            incomplete: true,
            ..
        })
    ));
    assert!(matches!(
        state.committed(&message()).unwrap(),
        ViewUpdate::Message {
            preview_prefix: None,
            ..
        }
    ));
    state.reset("new");
    assert!(state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap()
        .is_none());
}
#[test]
fn invalid_frames_and_message_content_fail_closed() {
    let mut state = Conversation::default();
    state.reset("epoch");
    assert!(state.live(&LiveFrame::default()).is_err());
    let mut invalid = frame(0, Payload::Started(AttemptStarted {}));
    assert!(state.live(&invalid).is_err());
    invalid.first_seq = 1;
    invalid.last_seq = 1;
    invalid.block_id.clear();
    invalid.payload = Some(Payload::Delta(LiveBlockDelta {
        kind: whalerein_proto::BlockKind::Text as i32,
        text: "x".into(),
    }));
    assert!(state.live(&invalid).is_err());
    assert!(state.committed(&MessageUpsert::default()).is_err());
    let mut invalid = message();
    invalid.message.as_mut().unwrap().message_id.clear();
    assert!(state.committed(&invalid).is_err());
}
#[test]
fn identical_native_settlement_advances_the_attempt_without_reprinting() {
    let mut fold = Conversation::default();
    fold.reset("epoch");
    fold.live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    fold.live(&delta(2, WireBlockKind::Text, "x")).unwrap();
    assert!(fold
        .live(&reset(3, WireBlockKind::Text, "x"))
        .unwrap()
        .is_none());
    let next = fold.live(&delta(4, WireBlockKind::Text, "y")).unwrap();
    assert!(matches!(
        next,
        Some(ViewUpdate::Preview {
            incomplete: false,
            ..
        })
    ));
    assert!(matches!(
        fold.committed(&message()).unwrap(),
        ViewUpdate::Message {
            preview_prefix: Some(PreviewPrefix { text_bytes: 2, .. }),
            ..
        }
    ));
}

#[test]
fn block_level_resets_keep_other_blocks_and_the_commit_prefix() {
    fn block_frame(seq: u64, block: &str, kind: BlockKind, text: &str, replace: bool) -> LiveFrame {
        let payload = if replace {
            Payload::Reset(LiveBlockReset {
                kind: kind as i32,
                text: text.into(),
            })
        } else {
            Payload::Delta(LiveBlockDelta {
                kind: kind as i32,
                text: text.into(),
            })
        };
        let mut frame = frame(seq, payload);
        frame.block_id = block.into();
        frame
    }
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state
        .live(&block_frame(2, "a", BlockKind::Text, "hello ", false))
        .unwrap();
    assert!(matches!(
        state
            .live(&block_frame(3, "b", BlockKind::Text, "world", false))
            .unwrap(),
        Some(ViewUpdate::Preview {
            incomplete: false,
            ..
        })
    ));
    // A contiguous block reset replaces only block b; block a and the
    // attempt's integrity survive.
    let reset = state
        .live(&block_frame(4, "b", BlockKind::Text, "there", true))
        .unwrap()
        .unwrap();
    assert!(matches!(
        reset,
        ViewUpdate::Preview {
            replace: true,
            incomplete: false,
            ..
        }
    ));
    let committed = MessageUpsert {
        message: Some(WireConversationMessage {
            message_id: "m".into(),
            role: WireMessageRole::Assistant as i32,
            blocks: vec![
                text_block("a", "hello "),
                text_block("b", "there"),
                tool_block(
                    "tool",
                    activity(
                        "c",
                        &[WireToolStage::Execution],
                        WireToolOutcome::Succeeded,
                        "Read",
                    ),
                ),
            ],
            ..Default::default()
        }),
        origin: frame(1, Payload::Started(AttemptStarted {})).attempt,
    };
    let update = state.committed(&committed).unwrap();
    assert!(matches!(
        update,
        ViewUpdate::Message {
            preview_prefix: Some(PreviewPrefix {
                text_bytes: 11,
                reasoning_bytes: 0
            }),
            ..
        }
    ));
    assert_eq!(state.tools.len(), 1);
    assert_eq!(state.take_activity_updates().len(), 1);
}

#[test]
fn preview_memory_settlement_and_admission_have_explicit_limits() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state
        .live(&delta(
            2,
            WireBlockKind::Text,
            &"x".repeat(PREVIEW_BYTES + 1),
        ))
        .unwrap();
    assert_eq!(state.active["a"].text_len(), 0);
    assert!(!state.active["a"].intact);
    state
        .live(&frame(
            3,
            Payload::Ended(AttemptEnded {
                outcome: WireAttemptOutcome::Abandoned as i32,
            }),
        ))
        .unwrap();
    assert!(state.active.is_empty());
    for index in 0..ATTEMPTS {
        let mut f = frame(1, Payload::Started(AttemptStarted {}));
        f.attempt.as_mut().unwrap().attempt_id = index.to_string();
        state.live(&f).unwrap();
    }
    let mut extra = frame(1, Payload::Started(AttemptStarted {}));
    extra.attempt.as_mut().unwrap().attempt_id = "extra".into();
    assert!(state.live(&extra).is_err());
    state.completed.clear();
    for index in 0..=SETTLED {
        state.settle(&index.to_string());
    }
    assert_eq!(state.completed.len(), SETTLED);
    state.completed.front_mut().unwrap().1 = Instant::now() - Duration::from_secs(61);
    state.expire();
    assert_eq!(state.completed.len(), SETTLED - 1);
}

#[test]
fn duplicate_and_late_frames_after_commit_do_not_reopen_the_attempt() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state.live(&delta(2, WireBlockKind::Text, "x")).unwrap();
    state.committed(&message()).unwrap();
    assert!(state
        .live(&delta(3, WireBlockKind::Text, "late"))
        .unwrap()
        .is_none());
    assert!(state.active.is_empty());
}

#[test]
fn interrupted_attempt_clears_preview_and_late_frames_cannot_reopen_it() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state
        .live(&delta(2, WireBlockKind::Text, "partial"))
        .unwrap();
    let ended = state
        .live(&frame(
            3,
            Payload::Ended(AttemptEnded {
                outcome: WireAttemptOutcome::Interrupted as i32,
            }),
        ))
        .unwrap();
    assert!(matches!(
        ended,
        Some(ViewUpdate::AttemptEnded {
            outcome: AttemptOutcome::Interrupted,
            ..
        })
    ));
    assert!(state.active.is_empty());
    assert!(state
        .live(&delta(4, WireBlockKind::Text, "late"))
        .unwrap()
        .is_none());
    // Only a Source commit survives; a fresh Attempt starts cleanly.
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    assert!(matches!(
        state.live(&delta(2, WireBlockKind::Text, "fresh")).unwrap(),
        Some(ViewUpdate::Preview { text, .. }) if text == "fresh"
    ));
}

#[test]
fn parallel_out_of_order_tool_calls_keep_one_activity_and_earliest_order() {
    let mut tools = ToolActivities::default();
    let mut result_b = activity(
        "call-b",
        &[WireToolStage::Settlement],
        WireToolOutcome::Succeeded,
        "",
    );
    result_b.result = vec![WireToolResultPart {
        content: Some(wire_part::Content::Text(WireTextContent {
            text: "b done".into(),
        })),
    }];
    tools.merge(result_b.into());
    tools.merge(
        activity(
            "call-a",
            &[WireToolStage::Preparation],
            WireToolOutcome::Unspecified,
            "Read",
        )
        .into(),
    );
    tools.merge(
        activity(
            "call-b",
            &[WireToolStage::Preparation, WireToolStage::Execution],
            WireToolOutcome::Unspecified,
            "Bash",
        )
        .into(),
    );
    tools.merge(
        activity(
            "call-a",
            &[WireToolStage::Settlement],
            WireToolOutcome::Succeeded,
            "Read",
        )
        .into(),
    );
    assert_eq!(tools.len(), 2);
    let ordered = tools.ordered();
    assert_eq!(ordered[0].id.call_id, "call-b");
    assert_eq!(ordered[1].id.call_id, "call-a");
    assert!(ordered[0].call_missing);
    assert_eq!(ordered[0].state, ToolState::Succeeded);
    assert_eq!(ordered[1].state, ToolState::Succeeded);
}

#[test]
fn tool_stage_merge_and_result_precedence_are_one_activity_per_call() {
    let mut tools = ToolActivities::default();
    let mut dispatch = ToolActivity::from(activity(
        "call-1",
        &[WireToolStage::Preparation, WireToolStage::Execution],
        WireToolOutcome::Unspecified,
        "Read",
    ));
    dispatch.attempt = Some(AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    let merged = tools.merge(dispatch);
    assert_eq!(merged.state, ToolState::Running);
    assert_eq!(
        merged.stages,
        vec![ToolStage::Preparation, ToolStage::Execution]
    );

    let mut late_progress = activity(
        "call-1",
        &[WireToolStage::Progress],
        WireToolOutcome::Unspecified,
        "Read",
    );
    late_progress.progress = Some("half".into());
    assert_eq!(
        tools.merge(late_progress.into()).progress.as_deref(),
        Some("half")
    );

    let mut result = activity(
        "call-1",
        &[WireToolStage::Settlement],
        WireToolOutcome::Succeeded,
        "Read",
    );
    result.result = vec![WireToolResultPart {
        content: Some(wire_part::Content::Text(WireTextContent {
            text: "done".into(),
        })),
    }];
    let merged = tools.merge(result.into()).clone();
    assert_eq!(merged.state, ToolState::Succeeded);
    assert_eq!(merged.result.len(), 1);
    assert!(merged.progress.is_none());
    assert_eq!(tools.len(), 1);

    // A late dispatch must not regress the settled activity or its result.
    let late = activity(
        "call-1",
        &[WireToolStage::Execution],
        WireToolOutcome::Unspecified,
        "Read",
    );
    let merged = tools.merge(late.into()).clone();
    assert_eq!(merged.state, ToolState::Succeeded);
    assert_eq!(merged.result.len(), 1);
    assert_eq!(tools.ordered().len(), 1);
}

#[test]
fn result_first_activity_is_call_missing_and_stable_across_pages() {
    let mut tools = ToolActivities::default();
    let first = ToolActivity::from(activity(
        "call-2",
        &[WireToolStage::Settlement],
        WireToolOutcome::Succeeded,
        "",
    ));
    assert!(tools.merge(first).call_missing);
    let dispatch = ToolActivity::from(activity(
        "call-2",
        &[WireToolStage::Preparation, WireToolStage::Execution],
        WireToolOutcome::Unspecified,
        "Read",
    ));
    let merged = tools.merge(dispatch).clone();
    assert_eq!(merged.name, "Read");
    assert_eq!(merged.state, ToolState::Succeeded);
    assert!(merged.call_missing);
    let mut page = ToolActivities::default();
    page.absorb(tools.ordered().into_iter().cloned());
    assert_eq!(page.len(), 1);
    assert_eq!(page.get("call-2"), tools.get("call-2"));
}

#[test]
fn failed_result_and_failure_code_are_preserved() {
    let mut tools = ToolActivities::default();
    let mut failed = activity(
        "call-3",
        &[WireToolStage::Settlement],
        WireToolOutcome::Failed,
        "Bash",
    );
    failed.failure_code = Some("exit_1".into());
    let merged = tools.merge(failed.into()).clone();
    assert_eq!(merged.state, ToolState::Failed);
    assert_eq!(merged.failure_code.as_deref(), Some("exit_1"));
}

#[test]
fn abandoned_preparation_is_marked_and_settled_activity_is_kept() {
    let mut tools = ToolActivities::default();
    let mut preparing = ToolActivity::from(activity(
        "call-4",
        &[WireToolStage::Preparation],
        WireToolOutcome::Unspecified,
        "Read",
    ));
    preparing.attempt = Some(AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    tools.merge(preparing);
    let mut settled = ToolActivity::from(activity(
        "call-5",
        &[WireToolStage::Preparation, WireToolStage::Settlement],
        WireToolOutcome::Succeeded,
        "Read",
    ));
    settled.attempt = Some(AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    tools.merge(settled);
    tools.abandon_attempt(&AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    assert_eq!(tools.get("call-4").unwrap().state, ToolState::Abandoned);
    assert_eq!(tools.get("call-5").unwrap().state, ToolState::Succeeded);
}

#[test]
fn a_later_result_settles_an_activity_whose_earlier_attempt_was_abandoned() {
    let mut tools = ToolActivities::default();
    let mut preparing = ToolActivity::from(activity(
        "call-6",
        &[WireToolStage::Preparation],
        WireToolOutcome::Unspecified,
        "Read",
    ));
    preparing.attempt = Some(AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    tools.merge(preparing);
    tools.abandon_attempt(&AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a".into(),
    });
    assert_eq!(tools.get("call-6").unwrap().state, ToolState::Abandoned);
    let result = activity(
        "call-6",
        &[WireToolStage::Execution, WireToolStage::Settlement],
        WireToolOutcome::Succeeded,
        "Read",
    );
    let merged = tools.merge(result.into()).clone();
    assert_eq!(merged.state, ToolState::Succeeded);
}

#[test]
fn cold_baseline_folds_tool_activities_without_emitting_them() {
    let mut state = Conversation::default();
    let baseline = committed(
        "prep",
        vec![tool_block(
            "tool",
            activity(
                "call-7",
                &[WireToolStage::Preparation],
                WireToolOutcome::Unspecified,
                "Read",
            ),
        )],
    );
    state.mark_delivered(&baseline);
    assert!(state.take_activity_updates().is_empty());
    assert_eq!(
        state.tools.get("call-7").unwrap().state,
        ToolState::Preparing
    );
    let result = committed(
        "result",
        vec![tool_block(
            "tool",
            activity(
                "call-7",
                &[WireToolStage::Execution, WireToolStage::Settlement],
                WireToolOutcome::Succeeded,
                "Read",
            ),
        )],
    );
    state.committed(&result).unwrap();
    assert_eq!(state.tools.len(), 1);
    assert_eq!(
        state.tools.get("call-7").unwrap().state,
        ToolState::Succeeded
    );
    let updates = state.take_activity_updates();
    assert_eq!(updates.len(), 1);
    assert!(matches!(updates[0], ViewUpdate::ToolActivity(_)));
}

#[test]
fn notice_categories_states_and_context_roles_are_typed_and_sanitized() {
    let notice = |category: WireNoticeCategory, summary: Option<&str>| WireContentBlock {
        block_id: "n".into(),
        content: Some(wire_content_block::Content::Notice(WireNoticeContent {
            category: category as i32,
            state: WireNoticeState::Started as i32,
            summary: summary.map(str::to_owned),
        })),
    };
    let upsert = MessageUpsert {
        message: Some(WireConversationMessage {
            message_id: "context".into(),
            role: WireMessageRole::Context as i32,
            blocks: vec![
                text_block("private", "secret prompt"),
                notice(WireNoticeCategory::Context, Some("context")),
                notice(WireNoticeCategory::Retry, Some("retry")),
            ],
            ..Default::default()
        }),
        origin: None,
    };
    let message: ConversationMessage = upsert.message.unwrap().into();
    assert_eq!(message.role, MessageRole::Context);
    assert_eq!(message.blocks.len(), 1);
    assert_eq!(message.blocks[0].block_id, "n");
    assert!(!message_text(&message).contains("secret"));
    let notices = message.notices();
    assert_eq!(notices.len(), 1);
    assert_eq!(notices[0].category, NoticeCategory::Context);
    assert_eq!(notices[0].state, NoticeState::Started);
    assert_eq!(notices[0].summary.as_deref(), Some("context"));

    let unknown = WireConversationMessage {
        message_id: "unknown".into(),
        role: WireMessageRole::Unknown as i32,
        blocks: vec![text_block("body", "unclassified")],
        ..Default::default()
    };
    let message: ConversationMessage = unknown.into();
    assert_eq!(message.role, MessageRole::Unknown);
    assert!(message.blocks.is_empty());

    let missing = WireConversationMessage {
        message_id: "missing".into(),
        role: 0,
        blocks: vec![text_block("body", "private")],
        ..Default::default()
    };
    let message: ConversationMessage = missing.into();
    assert_eq!(message.role, MessageRole::Unknown);
    assert!(message.blocks.is_empty());

    // Unknown categories are dropped without exposing their payload.
    let invalid = WireConversationMessage {
        message_id: "invalid".into(),
        role: WireMessageRole::Notice as i32,
        blocks: vec![WireContentBlock {
            block_id: "bad".into(),
            content: Some(wire_content_block::Content::Notice(WireNoticeContent {
                category: 99,
                state: 99,
                summary: Some("raw".into()),
            })),
        }],
        ..Default::default()
    };
    let message: ConversationMessage = invalid.into();
    assert!(message.blocks.is_empty());
}

#[test]
fn result_attachment_parts_keep_only_the_opaque_reference() {
    let wire = WireToolActivity {
        call_id: "call-file".into(),
        stages: vec![WireToolStage::Settlement as i32],
        name: "Write".into(),
        outcome: WireToolOutcome::Succeeded as i32,
        result: vec![
            WireToolResultPart {
                content: Some(wire_part::Content::Text(WireTextContent {
                    text: "saved".into(),
                })),
            },
            WireToolResultPart {
                content: Some(wire_part::Content::Attachment(
                    whalerein_proto::AttachmentContent {
                        media_type: "image/png".into(),
                        name: "image.png".into(),
                        size: 3,
                        available: true,
                        attachment_ref: "occurrence-1".into(),
                        cache_key: String::new(),
                        width: 0,
                        height: 0,
                    },
                )),
            },
        ],
        ..Default::default()
    };
    let activity = ToolActivity::from(wire);
    assert_eq!(activity.result.len(), 2);
    match &activity.result[1] {
        ToolResultPart::Attachment(attachment) => {
            assert_eq!(attachment.attachment_ref, "occurrence-1");
            assert_eq!(attachment.size, 3);
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[test]
fn a_first_live_frame_adopts_a_missing_epoch() {
    let mut conversation = Conversation::default();
    let frame = frame(1, Payload::Started(AttemptStarted {}));
    let (_, disposition) = conversation.live_decided(&frame).unwrap();
    assert_eq!(disposition, LiveDisposition::Applied);
    assert_eq!(conversation.epoch, "epoch");
    let (view, _) = conversation
        .live_decided(&delta(2, WireBlockKind::Text, "hi"))
        .unwrap();
    assert!(matches!(view, Some(ViewUpdate::Preview { .. })));
}

#[test]
fn settled_preview_does_not_drop_subsequent_turn_end_failure_with_lower_seq() {
    let mut conversation = Conversation::default();
    let (_, d1) = conversation
        .live_decided(&delta(5, WireBlockKind::Text, "partial"))
        .unwrap();
    assert_eq!(d1, LiveDisposition::Applied);

    // Step commits at seq 6, retaining its settled preview in `active`.
    let (view, d2) = conversation
        .live_decided(&frame(
            6,
            Payload::Ended(AttemptEnded {
                outcome: WireAttemptOutcome::Committed as i32,
            }),
        ))
        .unwrap();
    assert_eq!(d2, LiveDisposition::Applied);
    assert!(matches!(
        view,
        Some(ViewUpdate::AttemptEnded {
            outcome: AttemptOutcome::Committed,
            ..
        })
    ));

    // A subsequent authoritative turn-end failure for the same attempt id with
    // `last_seq <= attempt.last` must still be delivered (not dropped as
    // Duplicate).
    let (view, d3) = conversation
        .live_decided(&frame(
            1,
            Payload::Ended(AttemptEnded {
                outcome: WireAttemptOutcome::Abandoned as i32,
            }),
        ))
        .unwrap();
    assert_eq!(d3, LiveDisposition::Applied);
    assert!(matches!(
        view,
        Some(ViewUpdate::AttemptEnded {
            outcome: AttemptOutcome::Abandoned,
            ..
        })
    ));
}

#[test]
fn tool_state_labels_and_derivation_cover_every_path() {
    for (state, label) in [
        (ToolState::Unknown, "unknown"),
        (ToolState::Preparing, "preparing"),
        (ToolState::Running, "running"),
        (ToolState::Succeeded, "succeeded"),
        (ToolState::Failed, "failed"),
        (ToolState::Interrupted, "interrupted"),
        (ToolState::Abandoned, "abandoned"),
    ] {
        assert_eq!(state.as_str(), label);
    }

    let base = || ToolActivity::from(activity("call", &[], WireToolOutcome::Unspecified, "Read"));
    let with = |stages: &[WireToolStage], outcome: WireToolOutcome| {
        ToolActivity::from(activity("call", stages, outcome, "Read"))
    };
    assert_eq!(base().derived_state(), ToolState::Unknown);
    assert_eq!(
        with(&[WireToolStage::Preparation], WireToolOutcome::Unspecified).derived_state(),
        ToolState::Preparing
    );
    assert_eq!(
        with(&[WireToolStage::Execution], WireToolOutcome::Unspecified).derived_state(),
        ToolState::Running
    );
    let mut progress = base();
    progress.progress = Some("half".into());
    assert_eq!(progress.derived_state(), ToolState::Running);
    assert_eq!(
        with(&[WireToolStage::Settlement], WireToolOutcome::Unspecified).derived_state(),
        ToolState::Unknown
    );
    let mut result = base();
    result.result = vec![ToolResultPart::Text("done".into())];
    assert_eq!(result.derived_state(), ToolState::Unknown);
    for (outcome, state) in [
        (WireToolOutcome::Succeeded, ToolState::Succeeded),
        (WireToolOutcome::Failed, ToolState::Failed),
        (WireToolOutcome::Interrupted, ToolState::Interrupted),
    ] {
        assert_eq!(with(&[], outcome).derived_state(), state);
    }
    let mut abandoned = base();
    abandoned.state = ToolState::Abandoned;
    assert_eq!(abandoned.derived_state(), ToolState::Abandoned);
}

#[test]
fn client_enum_labels_round_trip_and_default_to_unspecified() {
    macro_rules! check {
        ($ty:ty, $unknown:expr, [$($value:expr => $label:expr),+ $(,)?]) => {{
            assert_eq!(<$ty>::default(), <$ty>::try_from(0).expect("unspecified value"));
            $(
                let value = <$ty>::try_from($value).expect("known wire value");
                assert_eq!(value.as_str_name(), $label);
                assert_eq!(<$ty>::from_str_name($label), Some(value));
            )+
            assert_eq!(<$ty>::from_str_name("whalerein/not-a-label"), None);
            let unknown = <$ty>::try_from(999);
            if $unknown {
                assert_eq!(unknown.expect("fallback value"), <$ty>::default());
            } else {
                assert!(unknown.is_err());
            }
        }};
    }

    check!(MessageRole, false, [
        0 => "MESSAGE_ROLE_UNSPECIFIED", 1 => "USER", 2 => "ASSISTANT",
        3 => "TOOL", 4 => "NOTICE", 5 => "CONTEXT", 6 => "UNKNOWN",
    ]);
    check!(RunPhase, false, [
        0 => "RUN_PHASE_UNSPECIFIED", 1 => "IDLE", 2 => "RUNNING",
        3 => "STOPPING", 4 => "SOURCE_UNAVAILABLE",
    ]);
    check!(AttemptOutcome, true, [
        0 => "ATTEMPT_OUTCOME_UNSPECIFIED", 1 => "COMMITTED", 2 => "ABANDONED",
        3 => "INTERRUPTED", 4 => "ATTEMPT_FAILED",
    ]);
    check!(ApprovalState, false, [
        0 => "APPROVAL_STATE_UNSPECIFIED", 1 => "APPROVAL_STATE_PENDING",
        2 => "APPROVAL_STATE_APPROVED", 3 => "APPROVAL_STATE_REJECTED",
        4 => "APPROVAL_STATE_EXPIRED", 5 => "APPROVAL_STATE_UNAVAILABLE",
    ]);
    check!(ApprovalDecision, false, [
        0 => "APPROVAL_DECISION_UNSPECIFIED", 1 => "APPROVAL_DECISION_APPROVE",
        2 => "APPROVAL_DECISION_REJECT",
    ]);
    check!(BlockKind, false, [
        0 => "BLOCK_KIND_UNSPECIFIED", 1 => "TEXT", 2 => "REASONING",
    ]);
    check!(ToolStage, true, [
        0 => "TOOL_STAGE_UNSPECIFIED", 1 => "PREPARATION", 2 => "EXECUTION",
        3 => "PROGRESS", 4 => "SETTLEMENT",
    ]);
    check!(ToolOutcome, true, [
        0 => "TOOL_OUTCOME_UNSPECIFIED", 1 => "SUCCEEDED", 2 => "FAILED",
        3 => "INTERRUPTED", 4 => "UNKNOWN",
    ]);
    check!(NoticeCategory, false, [
        0 => "NOTICE_CATEGORY_UNSPECIFIED", 1 => "RETRY", 2 => "MAX_OUTPUT",
        3 => "COMPACTION", 4 => "COMMAND", 5 => "CONTEXT", 6 => "OMISSION",
        7 => "UNSUPPORTED_CONTENT", 8 => "TURN",
    ]);
    check!(NoticeState, true, [
        0 => "NOTICE_STATE_UNSPECIFIED", 1 => "SCHEDULED", 2 => "STARTED",
        3 => "CANCELLED", 4 => "COMPLETED", 5 => "FAILED", 6 => "REACHED",
    ]);
}

// ---------------------------------------------------------------------------
// Turn settlement after a committed step and committed-attempt accounting
// ---------------------------------------------------------------------------

fn frame_for(attempt_id: &str, seq: u64, payload: Payload) -> LiveFrame {
    let mut frame = frame(seq, payload);
    frame.attempt.as_mut().unwrap().attempt_id = attempt_id.into();
    frame
}

fn ended(attempt_id: &str, seq: u64, outcome: WireAttemptOutcome) -> LiveFrame {
    frame_for(
        attempt_id,
        seq,
        Payload::Ended(AttemptEnded {
            outcome: outcome as i32,
        }),
    )
}

#[test]
fn a_failed_turn_end_overrides_a_committed_step_for_the_same_attempt() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state.live(&delta(2, WireBlockKind::Text, "x")).unwrap();
    // The step commits: its origin links and settles the preview attempt.
    let ViewUpdate::Message { preview_prefix, .. } = state.committed(&message()).unwrap() else {
        panic!("expected a committed message");
    };
    assert_eq!(
        preview_prefix,
        Some(PreviewPrefix {
            text_bytes: 1,
            reasoning_bytes: 0
        })
    );

    // The authoritative turn-end failure carries the same attempt identity. It
    // must still reach the turn state machine instead of being dropped as a
    // late frame for a settled attempt.
    let failure = state
        .live(&ended("a", 3, WireAttemptOutcome::Abandoned))
        .unwrap();
    assert!(
        matches!(
            failure,
            Some(ViewUpdate::AttemptEnded {
                outcome: AttemptOutcome::Abandoned,
                ..
            })
        ),
        "the turn-end failure must override the committed step: {failure:?}"
    );

    // One failure settles the turn; a repeated failure end is stale.
    assert!(state
        .live(&ended("a", 4, WireAttemptOutcome::Abandoned))
        .unwrap()
        .is_none());
    // A committed end for the settled attempt stays stale as well.
    assert!(state
        .live(&ended("a", 5, WireAttemptOutcome::Committed))
        .unwrap()
        .is_none());
}

#[test]
fn a_committed_end_settles_the_attempt_without_losing_its_preview_prefix() {
    let mut state = Conversation::default();
    state.reset("epoch");
    state
        .live(&frame(1, Payload::Started(AttemptStarted {})))
        .unwrap();
    state.live(&delta(2, WireBlockKind::Text, "x")).unwrap();
    // Ordering: the end frame arrives before the durable committed message
    // that links the same attempt through its origin.
    let end = state
        .live(&ended("a", 3, WireAttemptOutcome::Committed))
        .unwrap();
    assert!(matches!(
        end,
        Some(ViewUpdate::AttemptEnded {
            outcome: AttemptOutcome::Committed,
            ..
        })
    ));
    // The preview is settled: a late chunk cannot reopen it...
    assert!(state
        .live(&delta(4, WireBlockKind::Text, "late"))
        .unwrap()
        .is_none());
    // ...but the following origin-linked commit still reconciles the streamed
    // prefix so the committed text is not printed twice.
    let ViewUpdate::Message { preview_prefix, .. } = state.committed(&message()).unwrap() else {
        panic!("expected a committed message");
    };
    assert_eq!(
        preview_prefix,
        Some(PreviewPrefix {
            text_bytes: 1,
            reasoning_bytes: 0
        })
    );
    assert!(state.active.is_empty());
}

#[test]
fn committed_attempts_do_not_exhaust_the_preview_admission_budget() {
    let mut state = Conversation::default();
    state.reset("epoch");
    // Ten origin-less committed turns (the Codex shape: the assistant commit
    // carries no origin attempt and the committed end is its only settlement).
    for turn in 0..(ATTEMPTS as u32 + 2) {
        let attempt_id = format!("turn-{turn}");
        state
            .live(&frame_for(
                &attempt_id,
                1,
                Payload::Started(AttemptStarted {}),
            ))
            .unwrap();
        state
            .live(&frame_for(
                &attempt_id,
                2,
                Payload::Delta(LiveBlockDelta {
                    kind: WireBlockKind::Text as i32,
                    text: "step".into(),
                }),
            ))
            .unwrap();
        let mut upsert = message();
        upsert.origin = None;
        upsert.message.as_mut().unwrap().message_id = format!("m-{turn}");
        upsert.message.as_mut().unwrap().blocks = vec![text_block("text", "step")];
        state.committed(&upsert).unwrap();
        assert!(matches!(
            state
                .live(&ended(&attempt_id, 3, WireAttemptOutcome::Committed))
                .unwrap(),
            Some(ViewUpdate::AttemptEnded {
                outcome: AttemptOutcome::Committed,
                ..
            })
        ));
    }
    assert!(
        state.active.len() < ATTEMPTS,
        "settled committed attempts must not consume preview admission slots: {:?}",
        state.active.keys().collect::<Vec<_>>()
    );
    // A late chunk for an ended committed attempt is stale, not a reopened
    // preview.
    assert!(state
        .live(&frame_for(
            "turn-0",
            4,
            Payload::Delta(LiveBlockDelta {
                kind: WireBlockKind::Text as i32,
                text: "late".into(),
            }),
        ))
        .unwrap()
        .is_none());
}

#[test]
fn a_committed_end_without_a_preview_does_not_leave_an_active_attempt() {
    let mut state = Conversation::default();
    state.reset("epoch");
    // A completed turn whose attempt was never previewed (for example a watch
    // that joined mid-turn) reports a synthetic attempt identity.
    let end = state
        .live(&ended("turn:1", 1, WireAttemptOutcome::Committed))
        .unwrap();
    assert!(matches!(
        end,
        Some(ViewUpdate::AttemptEnded {
            outcome: AttemptOutcome::Committed,
            ..
        })
    ));
    assert!(
        state.active.is_empty(),
        "a committed end must not allocate a preview slot: {:?}",
        state.active.keys().collect::<Vec<_>>()
    );
}
