use super::*;
use crate::api::{
    PendingQueue, PendingQueueBlock, PendingQueueItem, QuestionBatchInfo, QuestionItemInfo,
    QuestionOptionInfo, QuestionStamp,
};
use crate::app_state::snapshot::{AppQuestionFreshness as ViewFreshness, PreviewKind};
use crate::conversation::{
    content_block, Approval, ApprovalDecision, ApprovalState, ConversationMessage, MessageRole,
    SessionState, ToolActivity, ToolActivityId, ToolOutcome, ToolStage, ToolState,
};

fn session() -> SessionRef {
    SessionRef::new("host", "session")
}

fn key() -> crate::api::SessionKey {
    session().key()
}

fn event(payload: SessionEventPayload) -> SessionEvent {
    SessionEvent {
        session: key(),
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload,
    }
}

fn conversation(update: ViewUpdate) -> SessionEvent {
    event(SessionEventPayload::Conversation(update))
}

fn approval() -> Approval {
    Approval {
        approval_id: "approval-1".into(),
        session_id: "session".into(),
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        digest: vec![0; 32],
        version: 2,
        expires_at_unix_ms: 10,
        state: ApprovalState::Pending,
        decision: ApprovalDecision::Unspecified,
        instance_id: "agent".into(),
        review_action: "ls".into(),
        review_target: "dir".into(),
        review_impact: "read".into(),
        review_availability: "complete".into(),
    }
}

fn state(running: bool, approvals: Vec<Approval>) -> SessionState {
    SessionState {
        session: Some(key()),
        live_epoch: "epoch".into(),
        revision: 1,
        history_head: String::new(),
        projection_id: "projection".into(),
        run_phase: if running {
            RunPhase::Running
        } else {
            RunPhase::Idle
        },
        approvals,
        approvals_loaded: true,
    }
}

fn message(id: &str, text: &str, role: MessageRole, at: i64) -> ConversationMessage {
    ConversationMessage {
        message_id: id.into(),
        role,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{id}-b"),
            content: Some(content_block::Content::Text(content_block::TextContent {
                text: text.into(),
            })),
        }],
        authored_at_unix_ms: at,
        delivery_id: None,
    }
}

fn history_page(messages: Vec<ConversationMessage>, continuation: Option<&str>) -> HistoryPage {
    HistoryPage {
        source: HistorySource::Online,
        projection: "p".into(),
        complete: false,
        messages,
        activities: Vec::new(),
        continuation: continuation.map(|value| value.parse().expect("continuation")),
    }
}

fn opened() -> ConversationStore {
    let mut store = ConversationStore::default();
    store.open(&session());
    store.apply_capabilities(
        Some(SessionCapabilities {
            delivery_modes: vec!["ENQUEUE_AFTER_RUN".into(), "STEER".into()],
            interrupt: true,
            ..SessionCapabilities::default()
        }),
        false,
    );
    store
}

#[test]
fn discard_local_item_removes_only_optimistic_rows() {
    let mut store = opened();
    let _ = store.begin_send("failed", 1, AppDeliveryChoice::Send);
    let item_id = store.snapshot().timeline[0].item_id.clone();
    store.discard_local_item(&item_id);
    assert!(store.snapshot().timeline.is_empty());

    store.timeline.push(item_from_message(
        &message("server-1", "committed", MessageRole::Assistant, 2),
        None,
    ));
    store.discard_local_item("server-1");
    assert_eq!(store.snapshot().timeline.len(), 1);
}

#[test]
fn snapshot_projects_the_work_only_marker_without_folding_the_timeline() {
    let mut store = opened();
    let work_only = ConversationMessage {
        message_id: "work-1".into(),
        role: MessageRole::Assistant,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: "work-1-r".into(),
            content: Some(content_block::Content::Reasoning(
                content_block::ReasoningContent {
                    text: "checking".into(),
                },
            )),
        }],
        authored_at_unix_ms: 2,
        delivery_id: None,
    };
    store.timeline.push(item_from_message(&work_only, None));
    store.timeline.push(item_from_message(
        &message("answer-1", "done", MessageRole::Assistant, 3),
        None,
    ));
    store
        .timeline
        .push(optimistic_user_item("local-1", "next", 4));

    let snapshot = store.snapshot();
    let markers: Vec<bool> = snapshot
        .timeline
        .iter()
        .map(|item| item.is_work_only)
        .collect();
    assert_eq!(
        markers,
        vec![true, false, false],
        "every snapshot item carries the pure classification"
    );
    assert_eq!(
        snapshot
            .timeline
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>(),
        vec!["work-1", "answer-1", "local-1"],
        "the snapshot timeline keeps the raw unfolded order"
    );
}

#[test]
fn connection_presentation_separates_sync_from_transport() {
    use crate::app_state::snapshot::SessionConnectionPresentation as Presentation;

    let mut store = opened();
    assert_eq!(
        store.snapshot().connection_presentation,
        Presentation::Syncing,
        "a live watch with no history baseline is still aligning"
    );
    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    assert_eq!(
        store.snapshot().connection_presentation,
        Presentation::Syncing,
        "the watch baseline alone does not finish history alignment"
    );

    let mut page = history_page(vec![message("m1", "hi", MessageRole::Assistant, 1)], None);
    page.complete = true;
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        crate::api::HistorySnapshot {
            page,
            continuity: crate::api::HistoryContinuity::Replacement,
        },
    )));
    assert_eq!(
        store.snapshot().connection_presentation,
        Presentation::Healthy { agent_count: None },
        "installing the authoritative history baseline finishes the sync"
    );

    store.pause();
    assert_eq!(
        store.snapshot().connection_presentation,
        Presentation::Reconnecting,
        "a paused page reports the transport layer, not syncing"
    );

    assert!(store.begin_reconnect_with_transport(true).is_some());
    assert_eq!(
        store.snapshot().connection_presentation,
        Presentation::Syncing,
        "resuming over an already-connected transport skips Reconnecting and enters Syncing directly"
    );
}

#[test]
fn an_unloaded_conversation_does_not_advertise_older_history() {
    let mut store = ConversationStore::default();
    store.open(&session());
    let snapshot = store.snapshot();
    // No page (and therefore no continuation) exists yet, so the shell
    // must not render an actionable "load older" affordance.
    assert!(!snapshot.history.has_more);
    assert!(!snapshot.history.can_load_older);
}

#[test]
fn open_and_close_reset_the_projection() {
    let mut store = opened();
    assert_eq!(store.snapshot().status, LoadStatus::Loading);
    assert!(store.snapshot().watch.live);
    store.begin_send("hello", 5, AppDeliveryChoice::Queue);
    store.close();
    let snapshot = store.snapshot();
    assert!(snapshot.session.is_none());
    assert!(snapshot.timeline.is_empty());
    assert_eq!(snapshot.status, LoadStatus::Idle);
    assert!(!snapshot.watch.live);
    assert_eq!(store.session(), None);
    assert_eq!(store.capabilities(), None);
    assert!(!store.running());
}

#[test]
fn state_updates_running_and_approvals() {
    let mut store = opened();
    let deltas = store.apply_event(&conversation(ViewUpdate::State(state(
        true,
        vec![approval()],
    ))));
    assert_eq!(deltas.len(), 1);
    assert!(matches!(deltas[0], LiveDelta::ApprovalsChanged { .. }));
    let snapshot = store.snapshot();
    assert!(snapshot.composer.can_interrupt);
    assert_eq!(snapshot.approvals.len(), 1);
    assert_eq!(snapshot.approvals[0].state, "APPROVAL_STATE_PENDING");
    assert!(store.approval("approval-1").is_some());
    assert_eq!(store.approval("approval-1").expect("approval").version, 2);
    assert!(store.remove_approval("approval-1", 2));
    assert!(!store.remove_approval("approval-1", 2));
    assert!(store.running());
}

#[test]
fn preview_and_tool_updates_emit_deltas() {
    let mut store = opened();
    let attempt = crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt".into(),
    };
    let deltas = store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: attempt.clone(),
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "Hello".into(),
        replace: false,
        incomplete: false,
    }));
    assert!(matches!(deltas[0], LiveDelta::TextDelta { ref chunk, .. } if chunk == "Hello"));
    let deltas = store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: attempt.clone(),
        block_id: "r1".into(),
        kind: crate::conversation::BlockKind::Reasoning,
        text: "think".into(),
        replace: true,
        incomplete: true,
    }));
    assert!(matches!(deltas[0], LiveDelta::ReasoningDelta { .. }));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.preview.blocks.len(), 2);
    assert_eq!(snapshot.preview.blocks[1].kind, PreviewKind::Reasoning);
    assert!(snapshot.preview.incomplete);

    let activity = ToolActivity {
        id: ToolActivityId {
            call_id: "call".into(),
        },
        name: "read".into(),
        summary: None,
        order: 1,
        state: ToolState::Running,
        stages: vec![ToolStage::Execution],
        progress: Some("1/2".into()),
        failure_code: None,
        result: Vec::new(),
        outcome: ToolOutcome::Unspecified,
        attempt: Some(attempt),
        call_missing: false,
        questions: Vec::new(),
    };
    let deltas = store.apply_event(&conversation(ViewUpdate::ToolActivity(activity)));
    assert!(matches!(deltas[0], LiveDelta::ToolDelta { .. }));
    assert_eq!(store.snapshot().preview.tools.len(), 1);
}

#[test]
fn committed_messages_reconcile_an_optimistic_bubble() {
    let mut store = opened();
    let client = store.begin_send("hello", 10, AppDeliveryChoice::Queue);
    let mut committed = message("m1", "hello", MessageRole::User, 11);
    committed.delivery_id = Some(client.clone());
    let deltas = store.apply_event(&conversation(ViewUpdate::Message {
        message: committed,
        origin: None,
        preview_prefix: None,
    }));
    assert!(deltas
        .iter()
        .any(|delta| matches!(delta, LiveDelta::MessageCommitted { .. })));
    let snapshot = store.snapshot();
    let item = snapshot.timeline.last().expect("item");
    assert_eq!(item.item_id, "m1");
    assert_eq!(item.state, ItemState::Committed);
    assert!(item.client_id.is_none());
}

#[test]
fn history_replacement_and_older_pages_merge() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: crate::history::HistoryPage {
                source: crate::history::HistorySource::Online,
                projection: "p".into(),
                complete: false,
                messages: vec![message("m1", "one", MessageRole::User, 1)],
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        },
    )));
    assert_eq!(store.snapshot().timeline.len(), 1);
    assert_eq!(store.snapshot().status, LoadStatus::Ready);
    let token = store.begin_older_history();
    store.apply_older_page(
        token,
        &crate::history::HistoryPage {
            source: crate::history::HistorySource::Cache,
            projection: "p".into(),
            complete: true,
            messages: vec![message("m0", "zero", MessageRole::User, 0)],
            activities: Vec::new(),
            continuation: None,
        },
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), 2);
    assert!(snapshot.history.complete);
    assert!(!snapshot.history.has_more);
    let token = store.begin_older_history();
    store.fail_older_history(token, AppError::from_code("timeout"));
    assert!(store.snapshot().history.error.is_some());
    assert_eq!(store.history_continuation(), None);
}

#[test]
fn older_pages_stop_at_the_window_bound() {
    let mut store = opened();
    for page in 0..10 {
        let messages = (0..100)
            .map(|index| {
                let at = i64::from(page * 100 + index);
                message(&format!("p{page}-m{index}"), "body", MessageRole::User, at)
            })
            .collect();
        let token = store.begin_older_history();
        store.apply_older_page(token, &history_page(messages, Some(&format!("c{page}"))));
    }

    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
    assert!(!snapshot.history.window_capped);
    assert!(snapshot.history.can_load_older);

    let token = store.begin_older_history();
    store.apply_older_page(
        token,
        &history_page(
            vec![message("older", "body", MessageRole::User, -1)],
            Some("c10"),
        ),
    );

    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
    assert!(snapshot.history.window_capped);
    assert!(!snapshot.history.can_load_older);
    assert!(!snapshot.history.loading);
    // A refused page must not advance the continuation, or the next page
    // would splice in front of a head that is no longer in the window.
    assert_eq!(store.history_continuation().as_deref(), Some("c9"));
}

fn bug075_snapshot(messages: Vec<ConversationMessage>, continuation: Option<&str>) -> SessionEvent {
    event(SessionEventPayload::HistorySnapshot(HistorySnapshot {
        page: history_page(messages, continuation),
        continuity: HistoryContinuity::Replacement,
    }))
}

fn bug075_ids(store: &ConversationStore) -> Vec<String> {
    store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect()
}

#[test]
fn bug075_stale_older_page_cannot_splice_after_replacement_or_cached_reload() {
    let p0: Vec<_> = (31..=60)
        .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
        .collect();
    let p1: Vec<_> = (61..=90)
        .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
        .collect();
    let old: Vec<_> = (1..=30)
        .map(|at| message(&format!("m{at}"), "body", MessageRole::User, at))
        .collect();
    let expected_new: Vec<String> = (61..=90).map(|at| format!("m{at}")).collect();

    // Disjoint newer Replacement lands while an older page (requested at
    // continuation c30) is in flight.
    let mut store = opened();
    store.apply_event(&bug075_snapshot(p0.clone(), Some("c30")));
    assert_eq!(store.history_continuation().as_deref(), Some("c30"));
    let token = store.begin_older_history();
    store.apply_event(&bug075_snapshot(p1.clone(), Some("c60")));
    assert_eq!(bug075_ids(&store), expected_new);
    store.apply_older_page(token, &history_page(old.clone(), Some("c0")));
    assert_eq!(
        bug075_ids(&store),
        expected_new,
        "a late older page from the replaced window must be dropped instead of spliced across the gap"
    );
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("c60"),
        "the stale page must not overwrite the replacement continuation"
    );
    assert!(!store.snapshot().history.loading);

    // Explicit cached-history reload replaces the window and resets
    // continuation; a late older response for the previous window is stale.
    let mut store = opened();
    store.apply_event(&bug075_snapshot(p0.clone(), Some("c30")));
    let token = store.begin_older_history();
    store.apply_cached_history(&p1);
    assert_eq!(bug075_ids(&store), expected_new);
    store.apply_older_page(token, &history_page(old.clone(), Some("c0")));
    assert_eq!(
        bug075_ids(&store),
        expected_new,
        "cached reload must invalidate the in-flight older-page request"
    );
    assert_eq!(store.history_continuation(), None);
    assert!(!store.snapshot().history.loading);

    // Authoritative empty replacement clears the window; a late older page
    // must not resurrect rows from the old history.
    let mut store = opened();
    store.apply_event(&bug075_snapshot(p0, Some("c30")));
    let token = store.begin_older_history();
    let mut empty = history_page(Vec::new(), None);
    empty.complete = true;
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: empty,
            continuity: HistoryContinuity::Replacement,
        },
    )));
    assert!(bug075_ids(&store).is_empty());
    store.apply_older_page(token, &history_page(old, Some("c0")));
    assert!(
        bug075_ids(&store).is_empty(),
        "a stale older page must not resurrect rows after an authoritative empty replacement"
    );
    assert_eq!(store.history_continuation(), None);
    assert!(!store.snapshot().history.loading);
}

#[test]
fn a_replacement_page_restores_paging() {
    let mut store = opened();
    store.history.window_capped = true;

    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: history_page(vec![message("m1", "one", MessageRole::User, 1)], Some("c1")),
            continuity: HistoryContinuity::Replacement,
        },
    )));

    let snapshot = store.snapshot();
    assert!(!snapshot.history.window_capped);
    assert!(snapshot.history.can_load_older);
}

#[test]
fn live_commits_evict_the_oldest_inside_the_bound() {
    let mut store = opened();
    let messages = (0..WINDOW_MAX_ITEMS)
        .map(|index| {
            message(
                &format!("m{index}"),
                "body",
                MessageRole::User,
                i64::try_from(index).unwrap_or(0),
            )
        })
        .collect();
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: history_page(messages, Some("c0")),
            continuity: HistoryContinuity::Replacement,
        },
    )));
    assert_eq!(store.snapshot().timeline.len(), WINDOW_MAX_ITEMS);

    for index in 0..3 {
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message(
                &format!("live{index}"),
                "reply",
                MessageRole::Assistant,
                i64::try_from(WINDOW_MAX_ITEMS + index).unwrap_or(0),
            ),
            origin: None,
            preview_prefix: None,
        }));
    }

    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), WINDOW_MAX_ITEMS);
    assert_eq!(
        snapshot.timeline.first().map(|item| item.item_id.as_str()),
        Some("m3")
    );
    assert_eq!(
        snapshot.timeline.last().map(|item| item.item_id.as_str()),
        Some("live2")
    );
    assert!(snapshot.history.window_capped);
    assert!(!snapshot.history.can_load_older);
}

#[test]
fn the_byte_budget_bounds_large_pages() {
    let mut store = opened();
    let body = "x".repeat(256 * 1024);
    let messages = (0..20)
        .map(|index| {
            message(
                &format!("b{index}"),
                &body,
                MessageRole::Assistant,
                i64::from(index),
            )
        })
        .collect();
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: history_page(messages, None),
            continuity: HistoryContinuity::Replacement,
        },
    )));

    let snapshot = store.snapshot();
    assert!(snapshot.timeline.len() < 20);
    assert_eq!(
        snapshot.timeline.last().map(|item| item.item_id.as_str()),
        Some("b19")
    );
    assert!(snapshot.history.window_capped);
}

#[test]
fn a_single_oversized_message_is_kept() {
    let mut store = opened();
    let body = "x".repeat(WINDOW_MAX_TEXT_BYTES + 1);
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: history_page(
                vec![message("huge", &body, MessageRole::Assistant, 1)],
                None,
            ),
            continuity: HistoryContinuity::Replacement,
        },
    )));

    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), 1);
    assert_eq!(snapshot.timeline[0].item_id, "huge");
    assert!(snapshot.history.window_capped);
}

#[test]
fn window_capped_only_appears_in_the_projection_when_set() {
    let mut store = opened();
    let value = serde_json::to_value(store.snapshot().history).expect("history json");
    assert!(value.get("window_capped").is_none());

    store.history.window_capped = true;
    let value = serde_json::to_value(store.snapshot().history).expect("history json");
    assert_eq!(value["window_capped"], serde_json::Value::Bool(true));
}

#[test]
fn question_events_project_batches_and_details() {
    let mut store = opened();
    let view = QuestionView::current(
        QuestionStamp {
            observation_epoch: "e".into(),
            revision: 1,
        },
        vec![QuestionBatchInfo {
            session_id: "session".into(),
            batch_id: "batch".into(),
            source_epoch: "e".into(),
            version: 1,
            digest: vec![0; 32],
            phase: "QUESTION_OPEN".into(),
            questions: vec![QuestionItemInfo {
                id: "q1".into(),
                question: "Continue?".into(),
                detail: Some("detail".into()),
                header: Some("Header".into()),
                options: vec![QuestionOptionInfo {
                    label: "Yes".into(),
                    description: Some("ok".into()),
                }],
                multi_select: true,
                intent: None,
            }],
            answerable: true,
            content_unavailable: false,
        }],
    );
    let deltas = store.apply_event(&event(SessionEventPayload::Questions(view)));
    assert!(matches!(
        deltas[0],
        LiveDelta::QuestionsChanged { batches: 1, .. }
    ));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.questions.freshness, ViewFreshness::Current);
    let batch = &snapshot.questions.batches[0];
    assert_eq!(batch.batch_id, "batch");
    assert_eq!(batch.questions[0].header.as_deref(), Some("Header"));
    assert!(batch.questions[0].multi_select);
    assert!(store.question_batch("batch").is_some());
    assert!(store.question_batch("missing").is_none());
}

#[test]
fn a_loading_question_baseline_does_not_erase_an_accepted_batch() {
    let mut store = opened();
    store.status = LoadStatus::Ready;
    let stamp = QuestionStamp {
        observation_epoch: "observation".into(),
        revision: 1,
    };
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::current(
            stamp,
            vec![QuestionBatchInfo {
                session_id: "session".into(),
                batch_id: "batch".into(),
                source_epoch: "observation".into(),
                version: 1,
                digest: vec![0; 32],
                phase: "QUESTION_OPEN".into(),
                questions: vec![QuestionItemInfo {
                    id: "q1".into(),
                    question: "Continue?".into(),
                    detail: None,
                    header: None,
                    options: Vec::new(),
                    multi_select: false,
                    intent: None,
                }],
                answerable: true,
                content_unavailable: false,
            }],
        ),
    )));
    assert_eq!(store.snapshot().questions.batches.len(), 1);
    assert!(matches!(
        store.activity_inputs(),
        Some(ActivityInputs {
            phase: SessionActivityPhase::AwaitingQuestion,
            ..
        })
    ));

    // A fresh observation attaches with a non-authoritative `loading`
    // baseline before its bounded question read returns. Only `Current`
    // may establish an empty pending collection, so the accepted batch
    // and its attention state must survive.
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::loading(),
    )));
    assert_eq!(
        store.snapshot().questions.batches.len(),
        1,
        "a non-authoritative question view must not erase an accepted batch"
    );
    assert!(matches!(
        store.activity_inputs(),
        Some(ActivityInputs {
            phase: SessionActivityPhase::AwaitingQuestion,
            ..
        })
    ));

    // An unavailable re-attach that carries no accepted state must not
    // wipe it either: the outage can outlast the re-attach attempt.
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::unavailable(None, Vec::new(), "host_offline"),
    )));
    assert_eq!(store.snapshot().questions.batches.len(), 1);

    // An Agent that does not support questions cannot answer them: the
    // stale batch must not remain actionable.
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::unsupported("unsupported"),
    )));
    assert!(store.snapshot().questions.batches.is_empty());
}

#[test]
fn same_batch_id_with_a_changed_guard_gets_a_new_guard_token() {
    fn batch(version: u64, source_epoch: &str, digest_byte: u8) -> QuestionBatchInfo {
        QuestionBatchInfo {
            session_id: "session".into(),
            batch_id: "batch".into(),
            source_epoch: source_epoch.into(),
            version,
            digest: vec![digest_byte; 32],
            phase: "QUESTION_OPEN".into(),
            questions: vec![QuestionItemInfo {
                id: "q1".into(),
                question: "Continue?".into(),
                detail: None,
                header: None,
                options: Vec::new(),
                multi_select: false,
                intent: None,
            }],
            answerable: true,
            content_unavailable: false,
        }
    }

    fn view(batch: QuestionBatchInfo) -> QuestionView {
        QuestionView::current(
            QuestionStamp {
                observation_epoch: "observation".into(),
                revision: 1,
            },
            vec![batch],
        )
    }

    fn token(store: &crate::app_state::stores::conversation::ConversationStore) -> String {
        let snapshot = store.snapshot();
        let batch = &snapshot.questions.batches[0];
        assert_eq!(batch.batch_id, "batch");
        assert!(!batch.guard_token.is_empty());
        batch.guard_token.clone()
    }

    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::Questions(view(batch(
        1, "epoch-a", 0,
    )))));
    let version_one = token(&store);

    store.apply_event(&event(SessionEventPayload::Questions(view(batch(
        2, "epoch-a", 0,
    )))));
    let version_two = token(&store);
    assert_ne!(
        version_two, version_one,
        "a batch version change under the same batch_id must invalidate edited UI state"
    );

    store.apply_event(&event(SessionEventPayload::Questions(view(batch(
        2, "epoch-b", 0,
    )))));
    let epoch_changed = token(&store);
    assert_ne!(
        epoch_changed, version_two,
        "a source epoch change under the same batch_id must invalidate edited UI state"
    );

    store.apply_event(&event(SessionEventPayload::Questions(view(batch(
        2, "epoch-b", 1,
    )))));
    let digest_changed = token(&store);
    assert_ne!(
        digest_changed, epoch_changed,
        "a digest change under the same batch_id must invalidate edited UI state"
    );

    store.apply_event(&event(SessionEventPayload::Questions(view(batch(
        2, "epoch-b", 1,
    )))));
    assert_eq!(
        token(&store),
        digest_changed,
        "an unchanged guard must keep the same token"
    );
}

#[test]
fn unsupported_question_freshness_and_unavailable_history_are_projected() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::unsupported("unsupported_capability"),
    )));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.questions.freshness, ViewFreshness::Unsupported);
    assert!(snapshot.questions.error.is_some());
    let deltas = store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "timeout".into(),
    }));
    assert!(matches!(deltas[0], LiveDelta::Notice { .. }));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.history.error.expect("error").code,
        ErrorCode::Timeout
    );
    assert_eq!(snapshot.status, LoadStatus::Failed);
    assert_eq!(snapshot.availability, ConversationAvailability::Unavailable);
    assert!(!snapshot.composer.can_send);
    assert!(!snapshot.composer.can_select_model);
}

#[test]
fn offline_history_keeps_a_cached_window_and_maps_availability() {
    let mut store = opened();
    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "host_offline".into(),
    }));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.status, LoadStatus::Ready);
    assert!(snapshot.history.cached);
    assert_eq!(snapshot.availability, ConversationAvailability::HostOffline);
    assert!(!snapshot.composer.can_send);

    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "conflict".into(),
    }));
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::AgentOffline
    );
}

#[test]
fn cached_history_snapshot_does_not_promote_connecting_to_live() {
    let mut store = opened();
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::Live
    );

    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: HistoryPage {
                source: HistorySource::Cache,
                projection: "p1".into(),
                complete: true,
                messages: vec![message("cached-1", "local", MessageRole::Assistant, 1)],
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        },
    )));
    let cached = store.snapshot();
    assert_eq!(cached.status, LoadStatus::Ready);
    assert!(cached.history.cached);
    assert_eq!(cached.availability, ConversationAvailability::Live);
    assert!(cached.composer.can_send);

    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    let after_state = store.snapshot();
    assert_eq!(after_state.availability, ConversationAvailability::Live);
    assert!(
        after_state.history.cached,
        "a live event must not claim the visible cached window is online history"
    );

    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: HistoryPage {
                source: HistorySource::Online,
                projection: "p1".into(),
                complete: true,
                messages: vec![message("online-1", "live", MessageRole::Assistant, 2)],
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        },
    )));
    let live = store.snapshot();
    assert_eq!(live.status, LoadStatus::Ready);
    assert!(!live.history.cached);
    assert_eq!(live.availability, ConversationAvailability::Live);
    assert!(live.composer.can_send);
}

#[test]
fn online_continuous_baseline_clears_cached_provenance() {
    let mut store = opened();
    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);
    assert!(store.snapshot().history.cached);

    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: HistoryPage {
                source: HistorySource::Online,
                projection: "p1".into(),
                complete: true,
                messages: vec![message("online-1", "live", MessageRole::Assistant, 2)],
                activities: Vec::new(),
                continuation: None,
            },
            // A cache-at-head open publishes its online baseline as a
            // continuous repair merge rather than a replacement.
            continuity: HistoryContinuity::Continuous,
        },
    )));

    let snapshot = store.snapshot();
    assert!(
        !snapshot.history.cached,
        "an accepted online baseline must end cached provenance"
    );
    assert!(snapshot.history.complete);
    assert!(snapshot.composer.can_send);
}

#[test]
fn a_stale_state_event_does_not_revive_a_resolved_approval() {
    let mut store = opened();
    let approval = approval();
    store.apply_event(&conversation(ViewUpdate::State(state(
        false,
        vec![approval.clone()],
    ))));
    assert_eq!(store.snapshot().approvals.len(), 1);
    assert!(store.remove_approval("approval-1", 2));
    assert!(store.snapshot().approvals.is_empty());

    // A State snapshot queued before the approval command settled arrives
    // after the local success path removed the card.
    store.apply_event(&conversation(ViewUpdate::State(state(
        false,
        vec![approval],
    ))));
    assert!(
        store.snapshot().approvals.is_empty(),
        "an older State snapshot must not resurrect a resolved approval"
    );
}

#[test]
fn an_unloaded_state_does_not_erase_a_known_pending_approval() {
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::State(state(
        true,
        vec![approval()],
    ))));
    assert_eq!(store.snapshot().approvals.len(), 1);

    // A fresh or resumed observation attaches with an empty approval cache
    // and a bounded ApprovalList read that is still in flight (or being
    // retried). Its baseline State is therefore not authoritative about the
    // pending set and must not silently clear the known approval prompt.
    let unloaded = SessionState {
        approvals_loaded: false,
        ..state(true, Vec::new())
    };
    let deltas = store.apply_event(&conversation(ViewUpdate::State(unloaded)));
    assert_eq!(
        store.snapshot().approvals.len(),
        1,
        "a retried approval read must not erase a known pending approval"
    );
    assert!(matches!(
        deltas
            .iter()
            .find(|delta| matches!(delta, LiveDelta::ApprovalsChanged { .. })),
        Some(LiveDelta::ApprovalsChanged { approvals, .. }) if approvals.len() == 1
    ));
}

#[test]
fn bug074_reconnect_and_pause_preserve_known_approval_until_authoritative_state() {
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::State(state(
        true,
        vec![approval()],
    ))));
    assert_eq!(store.snapshot().approvals.len(), 1);

    // Reconnect: the store deliberately keeps known approvals, but the new
    // paged observation attaches with approvals_loaded=false first.
    let _ = store.begin_reconnect();
    let unloaded = SessionState {
        approvals_loaded: false,
        ..state(true, Vec::new())
    };
    let deltas = store.apply_event(&conversation(ViewUpdate::State(unloaded.clone())));
    assert_eq!(
        store.snapshot().approvals.len(),
        1,
        "reconnect baseline must not erase a known pending approval before the bounded read returns"
    );
    assert!(
        !deltas.iter().any(|delta| matches!(
            delta,
            LiveDelta::ApprovalsChanged { approvals, .. } if approvals.is_empty()
        )),
        "no empty ApprovalsChanged delta may be published for an unloaded baseline"
    );

    // Pause/foreground resume follows the same unloaded baseline path.
    store.pause();
    store.apply_event(&conversation(ViewUpdate::State(unloaded)));
    assert_eq!(
        store.snapshot().approvals.len(),
        1,
        "pause/resume baseline must not erase a known pending approval"
    );

    // A real authoritative empty list still clears a resolved approval.
    let deltas = store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
    assert!(store.snapshot().approvals.is_empty());
    assert!(matches!(
        deltas
            .iter()
            .find(|delta| matches!(delta, LiveDelta::ApprovalsChanged { .. })),
        Some(LiveDelta::ApprovalsChanged { approvals, .. }) if approvals.is_empty()
    ));
}

#[test]
fn a_stale_questions_event_does_not_revive_an_answered_batch() {
    let mut store = opened();
    let view = QuestionView::current(
        QuestionStamp {
            observation_epoch: "e".into(),
            revision: 1,
        },
        vec![QuestionBatchInfo {
            session_id: "session".into(),
            batch_id: "batch".into(),
            source_epoch: "e".into(),
            version: 1,
            digest: vec![0; 32],
            phase: "QUESTION_OPEN".into(),
            questions: vec![QuestionItemInfo {
                id: "q1".into(),
                question: "Continue?".into(),
                detail: None,
                header: None,
                options: Vec::new(),
                multi_select: false,
                intent: None,
            }],
            answerable: true,
            content_unavailable: false,
        }],
    );
    store.apply_event(&event(SessionEventPayload::Questions(view.clone())));
    assert_eq!(store.snapshot().questions.batches.len(), 1);
    assert!(store.remove_question("batch", 1));
    assert!(store.snapshot().questions.batches.is_empty());

    store.apply_event(&event(SessionEventPayload::Questions(view)));
    assert!(
        store.snapshot().questions.batches.is_empty(),
        "a question collection queued before settlement must not resurrect the batch"
    );
}

fn replacement_snapshot(
    source: HistorySource,
    complete: bool,
    messages: Vec<ConversationMessage>,
) -> SessionEvent {
    event(SessionEventPayload::HistorySnapshot(HistorySnapshot {
        page: HistoryPage {
            source,
            projection: "p".into(),
            complete,
            messages,
            activities: Vec::new(),
            continuation: None,
        },
        continuity: HistoryContinuity::Replacement,
    }))
}

#[test]
fn online_complete_empty_replacement_clears_committed_rows_and_keeps_optimistic() {
    let mut store = opened();
    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);
    store.begin_send("pending", 2, AppDeliveryChoice::Send);

    store.apply_event(&replacement_snapshot(
        HistorySource::Online,
        true,
        Vec::new(),
    ));

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].state, ItemState::Pending);
    assert!(
        timeline.iter().all(|item| item.item_id != "cached-1"),
        "an authoritative online complete empty replacement clears committed rows"
    );
}

#[test]
fn cache_empty_replacement_preserves_the_committed_window() {
    let mut store = opened();
    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);

    store.apply_event(&replacement_snapshot(
        HistorySource::Cache,
        true,
        Vec::new(),
    ));

    assert!(
        store
            .snapshot()
            .timeline
            .iter()
            .any(|item| item.item_id == "cached-1"),
        "a cache page must never wipe the visible transcript"
    );
}

#[test]
fn incomplete_online_empty_replacement_preserves_the_committed_window() {
    let mut store = opened();
    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);

    store.apply_event(&replacement_snapshot(
        HistorySource::Online,
        false,
        Vec::new(),
    ));

    assert!(
        store
            .snapshot()
            .timeline
            .iter()
            .any(|item| item.item_id == "cached-1"),
        "an incomplete online page is not authoritative enough to clear the window"
    );
}

#[test]
fn a_live_event_clears_a_failed_conversation_status() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "host_offline".into(),
    }));
    assert_eq!(store.snapshot().status, LoadStatus::Failed);

    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.availability, ConversationAvailability::Live);
    assert!(snapshot.error.is_none());
    assert_ne!(
        snapshot.status,
        LoadStatus::Failed,
        "a live event proves the watch is attached; a stale failed status must not survive"
    );
}

#[test]
fn a_current_question_event_restores_live_availability() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "host_offline".into(),
    }));
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::HostOffline
    );

    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::current(
            QuestionStamp {
                observation_epoch: "e".into(),
                revision: 2,
            },
            Vec::new(),
        ),
    )));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.availability, ConversationAvailability::Live);
    assert!(
        snapshot.error.is_none(),
        "a current question collection proves the observation is attached"
    );
}

#[test]
fn an_initial_history_failure_survives_live_events_until_history_recovers() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "unavailable".into(),
    }));
    let failed = store.snapshot();
    assert_eq!(failed.status, LoadStatus::Failed);
    assert_eq!(failed.error.expect("error").code, ErrorCode::Unavailable);
    assert_eq!(
        failed.history.error.expect("history error").code,
        ErrorCode::Unavailable
    );
    assert_eq!(failed.availability, ConversationAvailability::AgentOffline);
    assert!(failed.timeline.is_empty());

    // Live connectivity proves the watch is attached, but it does not
    // supply the missing initial history baseline.
    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    store.apply_event(&event(SessionEventPayload::Questions(
        QuestionView::current(
            QuestionStamp {
                observation_epoch: "e".into(),
                revision: 2,
            },
            Vec::new(),
        ),
    )));
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-live", "live follow-up", MessageRole::Assistant, 20),
        origin: None,
        preview_prefix: None,
    }));
    let still_failed = store.snapshot();
    assert_eq!(
        still_failed.status,
        LoadStatus::Failed,
        "live traffic must not promote an unloaded history to ready"
    );
    assert_eq!(
        still_failed.error.expect("retained error").code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        still_failed
            .history
            .error
            .expect("retained history error")
            .code,
        ErrorCode::Unavailable
    );
    assert_eq!(
        still_failed.availability,
        ConversationAvailability::AgentOffline,
        "history availability must stay distinct from live connectivity"
    );

    // A real history baseline recovers the conversation.
    store.apply_event(&event(SessionEventPayload::HistorySnapshot(
        HistorySnapshot {
            page: HistoryPage {
                source: HistorySource::Online,
                projection: "p1".into(),
                complete: true,
                messages: vec![message(
                    "m-history",
                    "recovered history",
                    MessageRole::Assistant,
                    10,
                )],
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuity::Replacement,
        },
    )));
    let recovered = store.snapshot();
    assert_eq!(recovered.status, LoadStatus::Ready);
    assert!(recovered.error.is_none());
    assert!(recovered.history.error.is_none());
    assert_eq!(recovered.availability, ConversationAvailability::Live);
    assert!(!recovered.history.cached);
    assert!(recovered
        .timeline
        .iter()
        .any(|item| item.item_id == "m-history"));
}

#[test]
fn an_explicit_cached_history_reload_recovers_an_initial_history_failure() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "timeout".into(),
    }));
    assert_eq!(store.snapshot().status, LoadStatus::Failed);

    store.apply_cached_history(&[message(
        "cached-1",
        "local history",
        MessageRole::Assistant,
        1,
    )]);
    let recovered = store.snapshot();
    assert_eq!(recovered.status, LoadStatus::Ready);
    assert!(recovered.error.is_none());
    assert!(recovered.history.error.is_none());
    assert!(recovered.history.cached);
    assert!(recovered
        .timeline
        .iter()
        .any(|item| item.item_id == "cached-1"));
}

#[test]
fn history_failure_retention_and_authority_mapping_hold_for_each_reason() {
    // HostOffline-group interruptions are recovered by a live event (the
    // watch is attached again). Every other initial baseline failure,
    // including authority closure, must survive live traffic so a revoked
    // session never looks like a recoverable empty conversation.
    for (code, availability, retains_failure) in [
        ("unavailable", ConversationAvailability::AgentOffline, true),
        ("timeout", ConversationAvailability::Unavailable, true),
        ("conflict", ConversationAvailability::AgentOffline, true),
        (
            "authority_closed",
            ConversationAvailability::SessionDeleted,
            true,
        ),
        (
            "session_deleted",
            ConversationAvailability::SessionDeleted,
            true,
        ),
        ("host_offline", ConversationAvailability::HostOffline, false),
        ("not_paired", ConversationAvailability::HostOffline, false),
        (
            "observation_interrupted",
            ConversationAvailability::HostOffline,
            false,
        ),
    ] {
        let mut store = opened();
        store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
            code: code.into(),
        }));
        let failed = store.snapshot();
        assert_eq!(failed.status, LoadStatus::Failed, "{code}");
        assert_eq!(
            failed.availability, availability,
            "{code} mapped to the wrong availability"
        );
        assert!(failed.history.error.is_some(), "{code}");

        store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
        let after_live = store.snapshot();
        if retains_failure {
            assert_eq!(
                after_live.status,
                LoadStatus::Failed,
                "{code}: live traffic must not hide an unloaded history baseline"
            );
            assert!(
                after_live.error.is_some() && after_live.history.error.is_some(),
                "{code}: live traffic must not clear the history failure"
            );
            assert_eq!(
                after_live.availability, availability,
                "{code}: live traffic must not overwrite the authority availability"
            );
        } else {
            assert_ne!(
                after_live.status,
                LoadStatus::Failed,
                "{code}: a live event recovers a transport interruption"
            );
            assert!(
                after_live.error.is_none() && after_live.history.error.is_none(),
                "{code}: a live event clears the transport interruption"
            );
            assert_eq!(
                after_live.availability,
                ConversationAvailability::Live,
                "{code}"
            );
        }
    }
}

#[test]
fn queue_projection_flattens_blocks_and_actions() {
    let mut store = opened();
    let token = store.begin_queue();
    assert_eq!(store.snapshot().queue_status, LoadStatus::Loading);
    store.apply_queue(
        token,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: true,
            items: vec![PendingQueueItem {
                item_id: "item".into(),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: Some("d".into()),
                blocks: vec![
                    PendingQueueBlock::Text {
                        text: "hello".into(),
                    },
                    PendingQueueBlock::Attachment {
                        media_type: "image/png".into(),
                        name: "a.png".into(),
                        size: 3,
                        available: true,
                    },
                    PendingQueueBlock::Unavailable,
                ],
                actions: vec![
                    "QUEUE_ACTION_EDIT".into(),
                    "QUEUE_ACTION_REMOVE".into(),
                    "QUEUE_ACTION_PROMOTE".into(),
                    "OTHER".into(),
                ],
            }],
        },
    );
    let snapshot = store.snapshot();
    assert!(store.queue_available());
    let queue = snapshot.queue.expect("queue");
    assert!(queue.running);
    assert_eq!(queue.items[0].text, "hello");
    assert_eq!(queue.items[0].attachments[0].name, "a.png");
    assert_eq!(queue.items[0].actions.len(), 3);
    assert_eq!(
        queue.items[0].actions,
        vec![
            QueueItemAction::Edit,
            QueueItemAction::Remove,
            QueueItemAction::Promote
        ]
    );
    let token = store.begin_queue();
    store.fail_queue(token, AppError::from_code("conflict"));
    assert!(store.snapshot().queue_error.is_some());
}

#[test]
fn a_stale_queue_refresh_token_cannot_overwrite_the_newest_queue() {
    let mut store = opened();
    let stale = store.begin_queue();
    let newest = store.begin_queue();
    store.apply_queue(
        newest,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: false,
            items: vec![PendingQueueItem {
                item_id: "new".into(),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: None,
                blocks: vec![PendingQueueBlock::Text { text: "new".into() }],
                actions: Vec::new(),
            }],
        },
    );
    assert_eq!(
        store.snapshot().queue.as_ref().expect("queue").items[0].text,
        "new"
    );
    // The stale response and its failure both arrive last.
    store.apply_queue(
        stale,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: false,
            items: vec![PendingQueueItem {
                item_id: "old".into(),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: None,
                blocks: vec![PendingQueueBlock::Text { text: "old".into() }],
                actions: Vec::new(),
            }],
        },
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.queue.expect("queue").items[0].text, "new");
    assert_eq!(snapshot.queue_status, LoadStatus::Ready);
    store.fail_queue(stale, AppError::from_code("timeout"));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.queue_status, LoadStatus::Ready);
    assert!(snapshot.queue_error.is_none());
}

#[test]
fn a_failed_send_rpc_after_a_live_commit_converges_and_keeps_the_deferred_interrupt() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    // The user taps stop before the send RPC answers: the interrupt defers.
    assert!(!store.request_interrupt());
    // The Host commits the user message live before the RPC errors out.
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-user", "hello", MessageRole::User, 11),
        origin: None,
        preview_prefix: None,
    }));
    assert!(
        store.converge_send_after_live_commit(&client_id),
        "a live-committed send converges"
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert!(!snapshot
        .timeline
        .iter()
        .any(|item| item.state == ItemState::Pending));
    assert!(
        store.claim_deferred_interrupt(),
        "the converged deferred interrupt is claimed"
    );
    assert!(
        !store.claim_deferred_interrupt(),
        "the deferred interrupt is claimed once"
    );
    assert!(store.snapshot().composer.interrupting);
    // The claim consumed the armed stop; another convergence leaves none.
    assert!(store.converge_send_after_live_commit(&client_id));
    assert!(!store.claim_deferred_interrupt());
}

#[test]
fn a_claim_does_not_steal_a_deferred_stop_from_an_in_flight_send() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    // The user stops while the send is in flight: the stop is deferred and
    // no proof-driven claim may take it before the send is proven.
    assert!(!store.request_interrupt());
    assert!(
        !store.claim_deferred_interrupt(),
        "an in-flight send keeps the deferred stop unclaimed"
    );
    assert!(!store.snapshot().composer.interrupting);

    // The accepted receipt proves the send; the claim succeeds once.
    store.apply_send_receipt(
        &client_id,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-user".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.claim_deferred_interrupt());
    assert!(!store.claim_deferred_interrupt());
    assert!(store.snapshot().composer.interrupting);
    // A second user stop tap while the claimed RPC is in flight is ignored.
    assert!(!store.request_interrupt());
}

#[test]
fn an_unconfirmed_send_rpc_failure_still_reports_the_failure() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    assert!(
        !store.converge_send_after_live_commit(&client_id),
        "without live proof the caller must report the original failure"
    );
}

#[test]
fn send_receipts_and_failures_move_the_command_lifecycle() {
    let mut store = opened();
    let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
    let mut handle = CommandHandle {
        request_id: "r".into(),
        command_id: "c".into(),
        status: OnlineStatus::Succeeded,
        message_id: Some("m1".into()),
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    };
    store.apply_send_receipt(&client, &handle);
    assert_eq!(store.command_status(), AppCommandStatus::Settled);
    assert_eq!(store.snapshot().timeline[0].item_id, "m1");

    let client = store.begin_send("again", 4, AppDeliveryChoice::Queue);
    store.fail_send(&client, &AppError::from_code("conflict"));
    assert_eq!(store.command_status(), AppCommandStatus::Rejected);
    assert_eq!(store.snapshot().timeline[1].state, ItemState::Failed);

    let client = store.begin_send("maybe", 5, AppDeliveryChoice::Queue);
    store.fail_send(&client, &AppError::from_code("unknown"));
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
    assert_eq!(store.snapshot().timeline[2].state, ItemState::Uncertain);

    store.begin_interrupt();
    handle.status = OnlineStatus::HostAccepted;
    store.apply_command_receipt(&handle);
    assert_eq!(store.command_status(), AppCommandStatus::Accepted);
    store.fail_command(&AppError::from_code("timeout"));
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
    store.fail_command(&AppError::from_code("conflict"));
    assert_eq!(store.command_status(), AppCommandStatus::Rejected);
}

fn command_handle(command_id: &str, status: OnlineStatus) -> CommandHandle {
    CommandHandle {
        command_id: command_id.into(),
        request_id: format!("req-{command_id}"),
        status,
        message_id: Some(format!("msg-{command_id}")),
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    }
}

#[test]
fn bug076_auxiliary_receipt_cannot_replace_newer_send_banner() {
    let mut store = opened();
    // A queue/approval/question action starts while the banner is idle.
    let aux_token = store.begin_auxiliary_command();
    let aux_handle = command_handle("cmd-queue", OnlineStatus::Succeeded);
    // A newer send claims the composer banner before that receipt arrives.
    let client = store.begin_send("newer send", 10, AppDeliveryChoice::Send);
    assert_eq!(store.snapshot().command.status, AppCommandStatus::Submitted);
    assert!(
        !store.apply_auxiliary_receipt(aux_token, &aux_handle),
        "a stale auxiliary receipt must not overwrite a newer pending send banner"
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
    assert!(snapshot.command.command_id.is_none());
    assert_eq!(snapshot.command.delivery, Some(AppDeliveryChoice::Send));

    // The send settles; the late auxiliary receipt still must not replace
    // its settled identity/message/error banner.
    store.apply_send_receipt(
        &client,
        &command_handle("cmd-send", OnlineStatus::Succeeded),
    );
    let settled = store.snapshot().command;
    assert_eq!(settled.status, AppCommandStatus::Settled);
    assert_eq!(settled.command_id.as_deref(), Some("cmd-send"));
    assert!(!store.apply_auxiliary_receipt(aux_token, &aux_handle));
    let after = store.snapshot().command;
    assert_eq!(after.status, AppCommandStatus::Settled);
    assert_eq!(after.command_id.as_deref(), Some("cmd-send"));
    assert_eq!(after.message_id.as_deref(), Some("msg-cmd-send"));

    // A genuinely newer auxiliary action after the settled send can still
    // own and update the banner.
    let newer_aux = store.begin_auxiliary_command();
    assert!(store.apply_auxiliary_receipt(newer_aux, &aux_handle));
    let updated = store.snapshot().command;
    assert_eq!(updated.status, AppCommandStatus::Settled);
    assert_eq!(updated.command_id.as_deref(), Some("cmd-queue"));
}

#[test]
fn bug076_auxiliary_failure_does_not_clear_inflight_interrupt_or_overwrite_newer_send() {
    let mut store = opened();
    store.begin_interrupt();
    assert!(store.snapshot().composer.interrupting);
    let aux_token = store.begin_auxiliary_command();
    // A question/queue failure lands while the stop RPC is still running.
    assert!(!store.fail_auxiliary_command(aux_token, &AppError::from_code("timeout"),));
    assert!(
        store.snapshot().composer.interrupting,
        "an unrelated auxiliary failure must not clear the in-flight stop guard"
    );
    assert_eq!(store.snapshot().command.status, AppCommandStatus::Submitted);

    // Only the interrupt's own failure clears interrupting and records the
    // failed interrupt outcome when the interrupt still owns the banner.
    store.fail_interrupt_command(&AppError::from_code("conflict"));
    assert!(!store.snapshot().composer.interrupting);
    assert_eq!(store.snapshot().command.status, AppCommandStatus::Rejected);
    assert_eq!(
        store
            .snapshot()
            .command
            .error
            .as_ref()
            .map(|error| error.code),
        Some(ErrorCode::Conflict)
    );

    // An older auxiliary failure after a newer send never overwrites the
    // send banner nor clears any stop state.
    let aux_token = store.begin_auxiliary_command();
    let _client = store.begin_send("newer", 20, AppDeliveryChoice::Send);
    assert!(!store.fail_auxiliary_command(aux_token, &AppError::from_code("timeout"),));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
    assert!(snapshot.command.error.is_none());
}

#[test]
fn a_rejected_command_receipt_records_its_failure_code() {
    let mut store = opened();
    let mut handle = CommandHandle {
        request_id: "r".into(),
        command_id: "c".into(),
        status: OnlineStatus::Rejected,
        message_id: None,
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    };
    store.apply_command_receipt(&handle);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
    assert_eq!(
        snapshot.command.error.as_ref().map(|error| error.code),
        Some(ErrorCode::HostRejected)
    );

    handle.status = OnlineStatus::HostOffline;
    store.apply_command_receipt(&handle);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
    assert_eq!(
        snapshot.command.error.as_ref().map(|error| error.code),
        Some(ErrorCode::HostOffline)
    );
}

#[test]
fn a_late_failure_does_not_unsettle_a_confirmed_send() {
    let mut store = opened();
    let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
    let handle = CommandHandle {
        request_id: "r".into(),
        command_id: "c".into(),
        status: OnlineStatus::Succeeded,
        message_id: Some("m1".into()),
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    };
    store.apply_send_receipt(&client, &handle);
    assert_eq!(store.command_status(), AppCommandStatus::Settled);

    store.fail_send(&client, &AppError::from_code("timeout"));
    assert_eq!(store.command_status(), AppCommandStatus::Settled);
    assert_eq!(store.snapshot().timeline[0].state, ItemState::Committed);
}

#[test]
fn a_late_acceptance_does_not_overwrite_a_settled_command() {
    let mut store = opened();
    let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
    store.apply_send_receipt(
        &newer,
        &CommandHandle {
            request_id: "req-new".into(),
            command_id: "cmd-new".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-new".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert_eq!(store.command_status(), AppCommandStatus::Settled);

    // An older concurrent send can report HostAccepted after the newer
    // one has already settled. That receipt belongs to the older bubble
    // and must not replace the settled command banner.
    store.apply_send_receipt(
        &older,
        &CommandHandle {
            request_id: "req-old".into(),
            command_id: "cmd-old".into(),
            status: OnlineStatus::HostAccepted,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert_eq!(snapshot.command.command_id.as_deref(), Some("cmd-new"));
    assert_eq!(snapshot.command.message_id.as_deref(), Some("m-new"));
}

fn settled_newer_turn() -> (ConversationStore, String) {
    let mut store = opened();
    let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
    store.apply_send_receipt(
        &newer,
        &CommandHandle {
            request_id: "req-new".into(),
            command_id: "cmd-new".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-new".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.snapshot().running);
    (store, older)
}

#[test]
fn a_late_failure_does_not_end_a_newer_settled_turn() {
    let (mut store, older) = settled_newer_turn();
    store.fail_send(&older, &AppError::from_code("conflict"));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert!(
        snapshot.running,
        "a failure for an older send must not clear the newer settled turn"
    );
}

#[test]
fn a_late_rejection_does_not_end_a_newer_settled_turn() {
    let (mut store, older) = settled_newer_turn();
    store.apply_send_receipt(
        &older,
        &CommandHandle {
            request_id: "req-old".into(),
            command_id: "cmd-old".into(),
            status: OnlineStatus::Rejected,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert!(
        snapshot.running,
        "a rejection for an older send must not clear the newer settled turn"
    );
}

#[test]
fn an_older_failure_still_clears_after_a_queued_send_settles() {
    let mut store = opened();
    let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    let newer = store.begin_send("second", 4, AppDeliveryChoice::Queue);
    store.apply_send_receipt(
        &newer,
        &CommandHandle {
            request_id: "req-new".into(),
            command_id: "cmd-new".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-new".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.snapshot().running);

    store.fail_send(&older, &AppError::from_code("conflict"));
    assert!(
        !store.snapshot().running,
        "a queued newer send must not keep a failed running send active"
    );
}

#[test]
fn a_queued_send_does_not_disable_the_settled_turn_guard() {
    let (mut store, older) = settled_newer_turn();
    let _queued = store.begin_send("third", 5, AppDeliveryChoice::Queue);
    assert!(store.snapshot().running);

    store.fail_send(&older, &AppError::from_code("conflict"));
    assert!(
        store.snapshot().running,
        "a queued send must not let an older failure clear the settled turn"
    );
}

#[test]
fn an_attempt_end_clears_the_active_turn_guard() {
    let mut store = opened();
    let first = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    store.apply_send_receipt(
        &first,
        &CommandHandle {
            request_id: "req-first".into(),
            command_id: "cmd-first".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-first".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.snapshot().running);
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-first".into(),
        },
        outcome: crate::conversation::AttemptOutcome::Committed,
    }));
    assert!(!store.snapshot().running);

    let next = store.begin_send("next", 4, AppDeliveryChoice::Steer);
    store.fail_send(&next, &AppError::from_code("conflict"));
    assert!(
        !store.snapshot().running,
        "an ended turn must not protect a later failed send"
    );
}

#[test]
fn a_late_receipt_for_an_older_send_cannot_restart_a_newer_ended_turn() {
    let mut store = opened();
    let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    let newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);
    store.apply_send_receipt(
        &newer,
        &CommandHandle {
            request_id: "req-new".into(),
            command_id: "cmd-new".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-new".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-new".into(),
        },
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "new output".into(),
        replace: false,
        incomplete: false,
    }));
    assert!(store.snapshot().running);

    // A delayed end for an older attempt belongs to that attempt, not to
    // the newer turn that is streaming now.
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-old".into(),
        },
        outcome: crate::conversation::AttemptOutcome::Committed,
    }));
    assert!(
        store.snapshot().running,
        "a stale attempt end must not stop the newer turn"
    );

    // The newer turn then ends for real.
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "attempt-new".into(),
        },
        outcome: crate::conversation::AttemptOutcome::Committed,
    }));
    assert!(!store.snapshot().running, "the newer turn ended");

    // Delayed control receipts for the older concurrent send arrive after
    // the newer turn ended. They may update only that older submission;
    // they must not restart the session or move the command banner back.
    for status in [OnlineStatus::HostAccepted, OnlineStatus::Succeeded] {
        store.apply_send_receipt(
            &older,
            &CommandHandle {
                request_id: "req-old".into(),
                command_id: "cmd-old".into(),
                status,
                message_id: (status == OnlineStatus::Succeeded).then(|| "m-old".into()),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        let snapshot = store.snapshot();
        assert!(
            !snapshot.running,
            "a late {status:?} for an older send must not restart the newer ended turn"
        );
        assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
        assert_eq!(snapshot.command.command_id.as_deref(), Some("cmd-new"));
        assert_eq!(snapshot.command.message_id.as_deref(), Some("m-new"));
    }
}

#[test]
fn an_older_send_outcome_cannot_replace_a_newer_pending_command_banner() {
    let mut store = opened();
    let older = store.begin_send("first", 3, AppDeliveryChoice::Steer);
    let _newer = store.begin_send("second", 4, AppDeliveryChoice::Steer);

    // The newer submission owns the banner while it is still pending.
    store.fail_send(&older, &AppError::from_code("conflict"));
    let snapshot = store.snapshot();
    assert_eq!(
        snapshot.command.status,
        AppCommandStatus::Submitted,
        "an older send's failure must not replace the newer submission's banner"
    );
    assert!(snapshot.command.error.is_none());
    assert_eq!(
        snapshot.timeline[0].state,
        ItemState::Failed,
        "the older submission still owns its own row"
    );

    // A late settlement for that older submission cannot take the banner
    // from the newer pending submission either.
    store.apply_send_receipt(
        &older,
        &CommandHandle {
            request_id: "req-old".into(),
            command_id: "cmd-old".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-old".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
    assert!(snapshot.command.command_id.is_none());
    assert!(snapshot.command.message_id.is_none());
    assert!(snapshot.running);
}

#[test]
fn an_earlier_send_failure_still_marks_its_bubble_failed_after_a_newer_send_settles() {
    let mut store = opened();
    let first = store.begin_send("first", 3, AppDeliveryChoice::Queue);
    let second = store.begin_send("second", 4, AppDeliveryChoice::Queue);
    let handle = CommandHandle {
        request_id: "r2".into(),
        command_id: "c2".into(),
        status: OnlineStatus::Succeeded,
        message_id: Some("m2".into()),
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    };
    store.apply_send_receipt(&second, &handle);
    assert_eq!(store.command_status(), AppCommandStatus::Settled);

    // The earlier send fails after the newer send settled: its optimistic
    // bubble must become Failed without unsettling the newer command view.
    store.fail_send(&first, &AppError::from_code("conflict"));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert_eq!(snapshot.timeline[0].item_id, "m2");
    assert_eq!(snapshot.timeline[0].state, ItemState::Committed);
    assert_eq!(snapshot.timeline[1].item_id, first);
    assert_eq!(snapshot.timeline[1].state, ItemState::Failed);
}

#[test]
fn finish_wait_does_not_overwrite_a_terminal_phase_with_cancelled() {
    let mut store = opened();
    store.begin_wait(Some("w1".into()));
    store.finish_wait(WaitPhase::Quiescent);
    let revision = store.revision();
    store.finish_wait(WaitPhase::Cancelled);
    assert_eq!(store.snapshot().wait.phase, WaitPhase::Quiescent);
    assert_eq!(store.revision(), revision);
}

#[test]
fn retrying_failed_text_reuses_the_bubble_as_pending() {
    let mut store = opened();
    let failed = store.begin_send("again", 4, AppDeliveryChoice::Queue);
    store.fail_send(&failed, &AppError::from_code("conflict"));
    assert_eq!(store.snapshot().timeline[0].state, ItemState::Failed);

    let retried = store.begin_send("again", 6, AppDeliveryChoice::Queue);
    let snapshot = store.snapshot();
    assert_eq!(retried, failed);
    assert_eq!(snapshot.timeline.len(), 1);
    assert_eq!(snapshot.timeline[0].state, ItemState::Pending);
    assert_eq!(snapshot.timeline[0].authored_at_unix_ms, 6);
    assert_eq!(snapshot.command.status, AppCommandStatus::Submitted);
}

#[test]
fn a_second_identical_send_while_pending_stays_a_separate_bubble() {
    let mut store = opened();
    let first = store.begin_send("same", 4, AppDeliveryChoice::Queue);
    let second = store.begin_send("same", 5, AppDeliveryChoice::Queue);
    assert_ne!(first, second);
    let snapshot = store.snapshot();
    assert_eq!(snapshot.timeline.len(), 2);
    assert_eq!(
        snapshot.timeline[0].client_id.as_deref(),
        Some(first.as_str())
    );
    assert_eq!(
        snapshot.timeline[1].client_id.as_deref(),
        Some(second.as_str())
    );
    assert!(snapshot
        .timeline
        .iter()
        .all(|item| item.state == ItemState::Pending));
}

#[test]
fn a_receipt_does_not_duplicate_a_message_already_loaded_from_history() {
    let mut store = opened();
    let client = store.begin_send("hello", 3, AppDeliveryChoice::Queue);
    store.apply_history_snapshot(&HistorySnapshot {
        page: crate::history::HistoryPage {
            source: crate::history::HistorySource::Online,
            projection: "p".into(),
            complete: false,
            messages: vec![message("m1", "hello", MessageRole::User, 4)],
            activities: Vec::new(),
            continuation: None,
        },
        continuity: HistoryContinuity::Replacement,
    });
    // The page and the optimistic bubble describe the same submission.
    assert_eq!(store.snapshot().timeline.len(), 2);

    store.apply_send_receipt(
        &client,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m1".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].item_id, "m1");
    assert_eq!(timeline[0].state, ItemState::Committed);
    assert_eq!(timeline[0].authored_at_unix_ms, 4);
}

#[test]
fn a_recovered_receipt_for_an_unknown_operation_does_not_settle_a_pending_send() {
    let mut store = opened();
    let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
    store.set_send_operation_id(&first, "op-first".into());
    let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
    store.set_send_operation_id(&second, "op-second".into());

    store.apply_recovered_receipt(
        "op-stale",
        &CommandHandle {
            command_id: "cmd-stale".into(),
            request_id: "op-stale".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-stale".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 2);
    assert!(timeline.iter().all(|item| item.state == ItemState::Pending));
    assert!(timeline
        .iter()
        .all(|item| item.client_id.as_deref() != Some("m-stale")));
}

#[test]
fn a_recovered_receipt_with_a_conflicting_operation_id_does_not_settle_a_sole_send() {
    let mut store = opened();
    let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
    store.set_send_operation_id(&first, "op-first".into());

    store.apply_recovered_receipt(
        "op-stale",
        &CommandHandle {
            command_id: "cmd-stale".into(),
            request_id: "req-stale".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-stale".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 1);
    assert_eq!(timeline[0].client_id.as_deref(), Some(first.as_str()));
    assert_eq!(timeline[0].state, ItemState::Pending);
    assert_ne!(timeline[0].item_id, "m-stale");
}

#[test]
fn a_recovered_receipt_matches_its_exact_operation_even_when_request_id_differs() {
    let mut store = opened();
    let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
    store.set_send_operation_id(&first, "op-first".into());
    let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
    store.set_send_operation_id(&second, "op-second".into());

    store.apply_recovered_receipt(
        "op-first",
        &CommandHandle {
            command_id: "cmd-first".into(),
            request_id: "host-req-99".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-first".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].item_id, "m-first");
    assert_eq!(timeline[0].state, ItemState::Committed);
    assert_eq!(timeline[1].client_id.as_deref(), Some(second.as_str()));
    assert_eq!(timeline[1].state, ItemState::Pending);
}

#[test]
fn an_identityless_receipt_does_not_choose_between_two_failed_bubbles() {
    let mut store = opened();
    let first = store.begin_send("first", 4, AppDeliveryChoice::Queue);
    let second = store.begin_send("second", 5, AppDeliveryChoice::Queue);
    store.fail_send(&first, &AppError::from_code("conflict"));
    store.fail_send(&second, &AppError::from_code("conflict"));

    store.apply_recovered_receipt(
        "",
        &CommandHandle {
            command_id: "cmd-unknown".into(),
            request_id: String::new(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-unknown".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 2);
    assert!(timeline.iter().all(|item| item.state == ItemState::Failed));
    assert!(timeline
        .iter()
        .all(|item| item.item_id != "m-unknown" && item.client_id.is_some()));
}

#[test]
fn delivery_validation_tracks_capabilities() {
    let mut store = opened();
    assert!(store.set_delivery(AppDeliveryChoice::Queue));
    assert!(!store.set_delivery(AppDeliveryChoice::Send));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.delivery.selected, Some(AppDeliveryChoice::Queue));
    assert_eq!(snapshot.delivery.choices.len(), 2);
}

#[test]
fn delivery_projects_the_effective_running_and_idle_modes() {
    let mut store = ConversationStore::default();
    assert_eq!(
        store.snapshot().delivery.running,
        Some(AppDeliveryChoice::Queue),
        "no source advertised yet: the native queue is the last resort"
    );
    store.open(&session());
    store.apply_capabilities(
        Some(SessionCapabilities {
            delivery_modes: vec![
                "START_IF_IDLE".into(),
                "ENQUEUE_AFTER_RUN".into(),
                "STEER".into(),
            ],
            interrupt: true,
            ..SessionCapabilities::default()
        }),
        false,
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.delivery.running, Some(AppDeliveryChoice::Queue));
    assert_eq!(snapshot.delivery.idle, Some(AppDeliveryChoice::Send));

    assert!(store.set_default_running_delivery(AppDeliveryChoice::Steer));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.delivery.running, Some(AppDeliveryChoice::Steer));
    assert_eq!(snapshot.delivery.idle, Some(AppDeliveryChoice::Send));
    assert_eq!(
        snapshot.delivery.selected,
        Some(AppDeliveryChoice::Queue),
        "the instance preference is not the user's explicit composer choice"
    );
}

#[test]
fn default_running_delivery_survives_open_close_pause_and_reconnect() {
    let mut store = opened();
    assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Queue);
    assert!(store.set_default_running_delivery(AppDeliveryChoice::Steer));
    let revision = store.revision();
    assert!(
        !store.set_default_running_delivery(AppDeliveryChoice::Steer),
        "re-recording the same preference must not bump the revision"
    );
    assert_eq!(store.revision(), revision);

    store.close();
    assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
    store.open(&session());
    store.apply_capabilities(
        Some(SessionCapabilities {
            delivery_modes: vec!["ENQUEUE_AFTER_RUN".into(), "STEER".into()],
            interrupt: true,
            ..SessionCapabilities::default()
        }),
        true,
    );
    assert_eq!(
        store.snapshot().delivery.running,
        Some(AppDeliveryChoice::Steer)
    );
    store.pause();
    assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
    store.begin_reconnect();
    assert_eq!(store.default_running_delivery(), AppDeliveryChoice::Steer);
    assert_eq!(
        store.snapshot().delivery.running,
        Some(AppDeliveryChoice::Steer)
    );
    store.apply_capabilities(None, false);
    assert_eq!(
        store.snapshot().delivery.running,
        Some(AppDeliveryChoice::Queue),
        "a source that does not advertise steer falls back to its own default"
    );
    assert_eq!(
        store.default_running_delivery(),
        AppDeliveryChoice::Steer,
        "the unsupported preference is retained, not rewritten"
    );
}

#[test]
fn failures_and_watch_end_are_visible() {
    let mut store = opened();
    store.watch_ended();
    let snapshot = store.snapshot();
    assert!(snapshot.watch.ended);
    assert!(!snapshot.watch.live);
    // A bare stream end carries no error, so it is a transient watch loss:
    // it stays recoverable and keeps the non-terminal offline projection.
    assert_eq!(snapshot.availability, ConversationAvailability::HostOffline);
    assert!(store.needs_auto_reconnect("host"));
    assert!(store.needs_resume_reconnect("host"));
    assert!(matches!(
        store.connection_presentation(),
        crate::app_state::snapshot::SessionConnectionPresentation::HostOffline { .. }
    ));
    assert!(!snapshot.running);
    store.open_failed(AppError::from_code("host_offline"));
    assert_eq!(store.snapshot().status, LoadStatus::Failed);
    assert!(store.snapshot().error.is_some());
    store.mark_ready();
    assert_eq!(store.snapshot().status, LoadStatus::Ready);
}

#[test]
fn auto_reconnect_skips_live_and_terminal_states() {
    let mut store = opened();
    assert!(!store.needs_auto_reconnect("host"));
    assert!(!store.needs_auto_reconnect("other-host"));

    // A Host/Agent outage is recoverable once the connection or catalog
    // says the source is back.
    store.open_failed(AppError::from_code("host_offline"));
    assert!(store.needs_auto_reconnect("host"));
    assert!(!store.needs_auto_reconnect("other-host"));

    // Authority, scope and missing-object failures are authoritative and
    // must not be retried just because the Host connection recovered.
    for terminal in [
        "revoked",
        "unauthorized",
        "authentication_required",
        "authorization_expired",
        "not_found",
        "protocol_version_incompatible",
        "unsupported_capability",
    ] {
        let mut store = opened();
        store.open_failed(AppError::from_code(terminal));
        assert!(
            !store.needs_auto_reconnect("host"),
            "{terminal} must not auto-reconnect"
        );
    }
}

#[test]
fn events_for_another_session_are_ignored_by_the_store() {
    let mut store = opened();
    let other = SessionEvent {
        session: crate::api::SessionKey {
            host_id: "host".into(),
            session_id: "other".into(),
        },
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: SessionEventPayload::HistoryUnavailable {
            code: "host_offline".into(),
        },
    };
    let deltas = store.apply_event(&other);
    assert!(deltas.is_empty());
    assert!(store.snapshot().history.error.is_none());
    assert!(store.snapshot().error.is_none());
    assert_eq!(store.snapshot().status, LoadStatus::Loading);
}

#[test]
fn attempt_end_and_reset_clear_preview_state() {
    let mut store = opened();
    let attempt = crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt".into(),
    };
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: attempt.clone(),
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "partial".into(),
        replace: false,
        incomplete: false,
    }));
    let deltas = store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: attempt.clone(),
        outcome: crate::conversation::AttemptOutcome::Interrupted,
    }));
    assert!(matches!(
        deltas[0],
        LiveDelta::AttemptEnded {
            committed: false,
            ..
        }
    ));
    let deltas = store.apply_event(&conversation(ViewUpdate::Reset));
    assert!(matches!(deltas[0], LiveDelta::Notice { .. }));
    assert!(store.snapshot().preview.is_empty());
}

#[test]
fn stale_attempt_end_does_not_clear_a_newer_preview() {
    let mut store = opened();
    let old = crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt-old".into(),
    };
    let current = crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "attempt-new".into(),
    };
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: current,
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "new output".into(),
        replace: false,
        incomplete: false,
    }));
    assert!(store.snapshot().running);

    // Previews are best-effort while control updates are reliable, so an
    // end for an older attempt can arrive after a newer attempt starts.
    let deltas = store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: old,
        outcome: crate::conversation::AttemptOutcome::Interrupted,
    }));

    assert!(
        deltas.is_empty(),
        "a stale attempt end must not be projected to the shell"
    );
    let snapshot = store.snapshot();
    assert!(snapshot.running);
    assert_eq!(snapshot.preview.attempt_id.as_deref(), Some("attempt-new"));
    assert_eq!(snapshot.preview.blocks.len(), 1);
    assert!(!snapshot.preview.incomplete);
}

#[test]
fn queue_action_labels_map_to_core_actions() {
    assert_eq!(
        core_queue_action(QueueItemAction::Edit),
        PendingQueueAction::Edit
    );
    assert_eq!(
        core_queue_action(QueueItemAction::Remove),
        PendingQueueAction::Remove
    );
    assert_eq!(
        core_queue_action(QueueItemAction::Promote),
        PendingQueueAction::Promote
    );
    assert!(queue_action("QUEUE_ACTION_EDIT").is_some());
    assert!(queue_action("nonsense").is_none());
}

#[test]
fn already_committed_message_does_not_steal_second_optimistic_send_with_same_text() {
    let mut store = opened();
    let first = store.begin_send("yes", 10, AppDeliveryChoice::Send);
    store.apply_send_receipt(
        &first,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m1".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    let second = store.begin_send("yes", 20, AppDeliveryChoice::Send);

    // Live event for the first already-committed message arrives while the
    // second send of identical text is still pending.
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m1", "yes", MessageRole::User, 11),
        origin: None,
        preview_prefix: None,
    }));

    let timeline = store.snapshot().timeline;
    assert_eq!(timeline.len(), 2);
    assert_eq!(timeline[0].item_id, "m1");
    assert_eq!(timeline[0].state, ItemState::Committed);
    assert_eq!(timeline[1].item_id, second);
    assert_eq!(timeline[1].state, ItemState::Pending);
}

#[test]
fn rejected_send_receipt_marks_optimistic_item_failed() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    store.apply_send_receipt(
        &client_id,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Rejected,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );

    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
    assert_eq!(snapshot.timeline.len(), 1);
    assert_eq!(snapshot.timeline[0].state, ItemState::Failed);
}

#[test]
fn open_resets_wait_and_close_clears_delivery_and_queue_error() {
    let mut store = opened();
    store.begin_wait(Some("w1".into()));
    store.finish_wait(WaitPhase::TimedOut);
    store.open(&SessionRef::new("host", "session-2"));
    assert_eq!(store.snapshot().wait.phase, WaitPhase::Idle);

    store.apply_capabilities(
        Some(SessionCapabilities {
            delivery_modes: vec!["ENQUEUE_AFTER_RUN".into()],
            ..SessionCapabilities::default()
        }),
        true,
    );
    assert!(store.set_delivery(AppDeliveryChoice::Queue));
    let token = store.begin_queue();
    store.fail_queue(token, AppError::from_code("host_offline"));
    store.close();
    let snapshot = store.snapshot();
    assert!(store.selected_delivery.is_none());
    assert!(snapshot.queue_error.is_none());
}

#[test]
fn tool_delta_carries_attempt_id_and_recovered_receipt_reconciles_optimistic_item() {
    let mut store = opened();
    let attempt = crate::conversation::AttemptRef {
        live_epoch: "epoch-1".into(),
        attempt_id: "attempt-1".into(),
    };
    let activity = crate::conversation::ToolActivity {
        id: crate::conversation::ToolActivityId {
            call_id: "call-1".into(),
        },
        name: "shell".into(),
        summary: Some("ls".into()),
        order: 1,
        state: crate::conversation::ToolState::Running,
        stages: vec![crate::conversation::ToolStage::Execution],
        progress: None,
        failure_code: None,
        result: Vec::new(),
        outcome: crate::conversation::ToolOutcome::Unspecified,
        attempt: Some(attempt),
        call_missing: false,
        questions: Vec::new(),
    };
    let deltas = store.apply_event(&conversation(ViewUpdate::ToolActivity(activity)));
    assert!(matches!(
        &deltas[0],
        LiveDelta::ToolDelta {
            attempt_id: Some(id),
            call_id,
            ..
        } if id == "attempt-1" && call_id == "call-1"
    ));

    let client_id = store.begin_send("retry me", 10, AppDeliveryChoice::Send);
    store.set_send_operation_id(&client_id, "op-123".into());
    store.fail_send(&client_id, &AppError::from_code("timed_out"));
    assert_eq!(
        store.snapshot().command.request_id.as_deref(),
        Some("op-123")
    );
    assert_eq!(store.snapshot().timeline[0].state, ItemState::Failed);
    assert_eq!(
        store.snapshot().timeline[0].operation_id.as_deref(),
        Some("op-123")
    );

    store.apply_recovered_receipt(
        "op-123",
        &CommandHandle {
            command_id: "cmd-recovered".into(),
            request_id: "req-recovered".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-recovered".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    let snapshot = store.snapshot();
    assert_eq!(snapshot.command.status, AppCommandStatus::Settled);
    assert_eq!(snapshot.timeline.len(), 1);
    assert_eq!(snapshot.timeline[0].item_id, "m-recovered");
    assert_eq!(snapshot.timeline[0].state, ItemState::Committed);
}

#[test]
fn active_preview_and_running_queue_enable_interrupt() {
    let mut store = opened();
    let attempt = crate::conversation::AttemptRef {
        live_epoch: "epoch-1".into(),
        attempt_id: "attempt-1".into(),
    };
    assert!(!store.snapshot().composer.can_interrupt);
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt,
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Reasoning,
        text: "thinking".into(),
        replace: false,
        incomplete: false,
    }));
    assert!(store.snapshot().running);
    assert!(store.snapshot().composer.can_interrupt);

    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    assert!(!store.snapshot().running);
    assert!(!store.snapshot().composer.can_interrupt);

    let token = store.begin_queue();
    store.apply_queue(
        token,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: true,
            items: Vec::new(),
        },
    );
    assert!(store.snapshot().running);
    assert!(store.snapshot().composer.can_interrupt);
}

#[test]
fn accepted_send_starts_running_and_assistant_commit_finishes_it() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    assert!(
        !store.snapshot().working,
        "unaccepted optimistic send must not project Agent working before delivery"
    );
    store.apply_send_receipt(
        &client_id,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-user".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.snapshot().running);
    assert!(store.snapshot().working);
    assert!(store.snapshot().composer.can_interrupt);

    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-assistant", "hi there", MessageRole::Assistant, 20),
        origin: None,
        preview_prefix: None,
    }));
    // Assistant message commit alone (e.g. a tool-call step) keeps running
    // active; authoritative State(Idle) or AttemptEnded clears running.
    assert!(store.snapshot().running);
    assert!(store.snapshot().working);
    store.apply_event(&conversation(ViewUpdate::State(
        crate::conversation::SessionState {
            session: None,
            live_epoch: "epoch".into(),
            revision: 2,
            history_head: "h2".into(),
            projection_id: "p1".into(),
            run_phase: crate::conversation::RunPhase::Idle,
            approvals: vec![],
            approvals_loaded: true,
        },
    )));
    assert!(!store.snapshot().running);
    assert!(!store.snapshot().working);
    assert!(!store.snapshot().composer.can_interrupt);
}

#[test]
fn working_only_state_transitions_bump_the_conversation_revision() {
    // An optimistic send projects running but not working. When the Host
    // confirms the turn, working flips without running changing; clients
    // that re-render on snapshot revisions must still observe it.
    let mut store = opened();
    let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    assert!(store.snapshot().running);
    assert!(!store.snapshot().working);
    let before = store.revision();
    store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
    assert!(store.snapshot().running);
    assert!(store.snapshot().working);
    assert!(
        store.revision() > before,
        "confirmed running must publish a working snapshot"
    );

    // A Host idle report while an optimistic send is still pending keeps
    // running true (the optimistic send owns it) but clears working.
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::State(state(true, Vec::new()))));
    assert!(store.snapshot().working);
    let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    assert!(store.snapshot().working);
    assert!(store.snapshot().running);
    let before = store.revision();
    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    assert!(store.snapshot().running);
    assert!(!store.snapshot().working);
    assert!(
        store.revision() > before,
        "authoritative idle must publish working=false"
    );
}

#[test]
fn interrupt_during_in_flight_send_defers_until_receipt_and_clears_running() {
    let mut store = opened();
    let client_id = store.begin_send("cancel me", 10, AppDeliveryChoice::Send);
    assert!(store.snapshot().running);
    assert!(store.snapshot().composer.can_interrupt);

    assert!(!store.request_interrupt());
    assert!(!store.snapshot().running);
    assert!(!store.snapshot().composer.can_interrupt);

    store.apply_send_receipt(
        &client_id,
        &CommandHandle {
            command_id: "cmd-1".into(),
            request_id: "req-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-user".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(store.deferred_interrupt_ready());
    assert!(!store.snapshot().running);
    assert!(store.claim_deferred_interrupt());
}

fn queued_store(texts: &[&str]) -> ConversationStore {
    let mut store = opened();
    let token = store.begin_queue();
    store.apply_queue(
        token,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: false,
            items: texts
                .iter()
                .map(|text| PendingQueueItem {
                    item_id: (*text).to_owned(),
                    placement: "QUEUE_PLACEMENT_BACK".into(),
                    delivery_id: None,
                    blocks: vec![PendingQueueBlock::Text {
                        text: (*text).to_owned(),
                    }],
                    actions: Vec::new(),
                })
                .collect(),
        },
    );
    store
}

fn queued_ids(store: &ConversationStore) -> Vec<String> {
    store
        .snapshot()
        .queue
        .expect("queue")
        .items
        .iter()
        .map(|item| item.item_id.clone())
        .collect()
}

#[test]
fn overlapping_queue_rollbacks_restore_every_refused_row_in_order() {
    // Both Host calls are refused. Each refusal undoes only its own delta, so
    // one rollback must not clobber the other's row (or drop it) the way a
    // whole-snapshot restore would — and the execution order must survive
    // whichever refusal settles first.
    for settle_second_first in [true, false] {
        let mut store = queued_store(&["a", "b", "c"]);
        let first = store.begin_queue_mutation("a", PendingQueueAction::Remove, "");
        let second = store.begin_queue_mutation("b", PendingQueueAction::Remove, "");
        assert_eq!(queued_ids(&store), ["c"]);

        if settle_second_first {
            assert!(store.rollback_queue_mutation(second));
            assert!(store.rollback_queue_mutation(first));
        } else {
            assert!(store.rollback_queue_mutation(first));
            assert!(store.rollback_queue_mutation(second));
        }

        assert_eq!(
            queued_ids(&store),
            ["a", "b", "c"],
            "settle_second_first={settle_second_first}"
        );
    }
}

#[test]
fn an_authoritative_queue_read_supersedes_a_pending_rollback() {
    let mut store = queued_store(&["a", "b"]);
    let rollback = store.begin_queue_mutation("a", PendingQueueAction::Remove, "");
    assert_eq!(queued_ids(&store), ["b"]);

    let token = store.begin_queue();
    store.apply_queue(
        token,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: false,
            items: vec![PendingQueueItem {
                item_id: "b".into(),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: None,
                blocks: vec![PendingQueueBlock::Text { text: "b".into() }],
                actions: Vec::new(),
            }],
        },
    );

    assert!(
        !store.rollback_queue_mutation(rollback),
        "a read that landed after the projection is newer truth"
    );
    assert_eq!(queued_ids(&store), ["b"]);
}

#[test]
fn a_hydrated_uncertain_send_does_not_latch_the_deferred_stop_gate() {
    let mut store = opened();
    // A crash during a send leaves a durable entry whose outcome this client
    // never learned. It can never receive a command-lane receipt, so it must
    // not own the deferred-stop gate for the rest of the conversation.
    store.hydrate_outbox_entries(&[crate::app_state::stores::outbox::OutboxEntry {
        client_id: "local-uncertain".into(),
        sequence: 1,
        operation_id: "op-uncertain".into(),
        session: session(),
        text: "maybe delivered".into(),
        delivery: AppDeliveryChoice::Send,
        attachments: crate::app_state::backend::SendAttachments::default(),
        created_at_unix_ms: 1,
        state: crate::app_state::stores::outbox::OutboxState::Uncertain {
            command_id: None,
            error: None,
        },
        interrupt_after_send: false,
        stop_dispatched: false,
        queued_behind_turn: false,
        accepted_pending_host_sync: false,
        baseline_user_ids: None,
        baseline_complete: false,
    }]);

    let client_id = store.begin_send("next", 10, AppDeliveryChoice::Send);
    assert!(
        !store.request_interrupt(),
        "the stop defers until the receipt"
    );
    store.apply_send_receipt(
        &client_id,
        &CommandHandle {
            request_id: "req-1".into(),
            command_id: "cmd-1".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("m-next".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    assert!(
        store.deferred_interrupt_ready(),
        "the receipt must be able to claim the deferred stop despite the hydrated uncertain row"
    );
    assert!(store.claim_deferred_interrupt());
}

#[test]
fn unavailable_or_failed_conversation_clears_running_state() {
    let mut store = opened();
    let _ = store.begin_send("hi", 10, AppDeliveryChoice::Send);
    assert!(store.snapshot().running);

    store.mark_unavailable(
        ConversationAvailability::Unavailable,
        AppError::from_code("internal"),
    );
    let snapshot = store.snapshot();
    assert!(!snapshot.running);
    assert!(!snapshot.composer.can_interrupt);
}

#[test]
fn failed_reconnect_clears_reconnecting_flag_and_preserves_history_error_code() {
    let mut store = ConversationStore::default();
    store.open(&SessionRef::new("host", "session"));
    let _ = store.begin_reconnect();
    assert!(store.snapshot().watch.reconnecting);

    store.mark_unavailable(
        ConversationAvailability::AgentOffline,
        AppError::new(ErrorCode::Unavailable),
    );
    let unavailable = store.snapshot();
    assert!(
        !unavailable.watch.reconnecting,
        "mark_unavailable must clear watch.reconnecting after a failed reconnect"
    );
    assert_eq!(
        unavailable.history.error.as_ref().map(|err| err.code),
        Some(ErrorCode::Unavailable),
        "mark_unavailable must preserve the caller error code on history.error"
    );

    let _ = store.begin_reconnect();
    assert!(store.snapshot().watch.reconnecting);
    store.open_failed(AppError::new(ErrorCode::Timeout));
    assert!(
        !store.snapshot().watch.reconnecting,
        "open_failed must clear watch.reconnecting after a failed reconnect"
    );
}

#[test]
fn reconciling_uncertain_send_via_live_message_clears_in_flight_send() {
    let mut store = opened();
    let client_id = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    store.fail_send(&client_id, &AppError::new(ErrorCode::Timeout));
    // Server commits the user message and emits it live; reconcile_optimistic matches it.
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-user", "hello", MessageRole::User, 11),
        origin: None,
        preview_prefix: None,
    }));
    // Server finishes turn and reports Idle.
    store.apply_event(&conversation(ViewUpdate::State(state(false, Vec::new()))));
    assert!(
        !store.snapshot().running,
        "State(Idle) after reconciled uncertain send must clear running"
    );
    assert!(
        store.request_interrupt(),
        "orphaned in_flight_sends must not defer future interrupts"
    );
}

#[test]
fn apply_send_receipt_resorts_promoted_message_ahead_of_pending_bubbles() {
    let mut store = opened();
    let first = store.begin_send("first", 10, AppDeliveryChoice::Send);
    let second = store.begin_send("second", 20, AppDeliveryChoice::Send);
    let handle = CommandHandle {
        command_id: "cmd-2".into(),
        request_id: "req-2".into(),
        status: OnlineStatus::Succeeded,
        message_id: Some("m-second".into()),
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    };
    store.apply_send_receipt(&second, &handle);
    let snapshot = store.snapshot();
    let ids: Vec<(&str, ItemState)> = snapshot
        .timeline
        .iter()
        .map(|item| (item.item_id.as_str(), item.state))
        .collect();
    assert_eq!(
        ids,
        vec![
            ("m-second", ItemState::Committed),
            (first.as_str(), ItemState::Pending),
        ],
        "committed items must precede pending optimistic bubbles"
    );
}

#[test]
fn an_optimistic_promotion_and_authoritative_echo_keep_chronological_order() {
    let mut store = opened();
    store.apply_history_snapshot(&HistorySnapshot {
        page: history_page(
            vec![message("a1", "earlier", MessageRole::Assistant, 1_000)],
            Some("older"),
        ),
        continuity: HistoryContinuity::Replacement,
    });
    // The device clock trails the Host clock: the local send time is 900
    // while the Host authored the previous row at 1_000.
    let client = store.begin_send("hello", 900, AppDeliveryChoice::Send);
    store.apply_send_receipt(
        &client,
        &CommandHandle {
            command_id: "cmd".into(),
            request_id: "req".into(),
            status: OnlineStatus::Succeeded,
            message_id: Some("u1".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        },
    );
    let ids = |store: &ConversationStore| {
        store
            .snapshot()
            .timeline
            .iter()
            .map(|item| item.item_id.clone())
            .collect::<Vec<_>>()
    };
    assert_eq!(
        ids(&store),
        ["a1", "u1"],
        "a just-accepted message must not jump ahead of earlier committed rows"
    );
    // A committed row can land between the local promotion and the
    // authoritative echo of the user's own message.
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("a2", "in between", MessageRole::Assistant, 1_002),
        origin: None,
        preview_prefix: None,
    }));
    // The authoritative echo carries the Host timestamp and must restore
    // the chronological position, not stay where the optimistic row sat.
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("u1", "hello", MessageRole::User, 1_005),
        origin: None,
        preview_prefix: None,
    }));
    assert_eq!(
        ids(&store),
        ["a1", "a2", "u1"],
        "the authoritative echo must place the committed message in order"
    );
}

#[test]
fn observation_interrupted_maps_to_host_offline_and_recovers_on_live_events() {
    let mut store = opened();
    let _ = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    store.apply_event(&SessionEvent {
        session: SessionRef::new("host", "session").key(),
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: SessionEventPayload::HistoryUnavailable {
            code: "observation_interrupted".into(),
        },
    });
    let interrupted = store.snapshot();
    assert_eq!(
        interrupted.availability,
        ConversationAvailability::HostOffline
    );
    assert_eq!(
        interrupted.error.expect("error").code,
        ErrorCode::HostOffline
    );
    assert!(!interrupted.running);
    assert!(interrupted.preview.is_empty());

    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-reply", "recovered", MessageRole::Assistant, 20),
        origin: None,
        preview_prefix: None,
    }));
    let recovered = store.snapshot();
    assert_eq!(recovered.availability, ConversationAvailability::Live);
    assert!(recovered.error.is_none());
    assert!(!recovered.history.cached);
}

#[test]
fn pause_and_reconnect_preserve_timeline_and_draft_and_clear_preview() {
    let mut store = opened();
    store.set_draft(Some("unsent draft".into()));
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m1", "hello", MessageRole::User, 10),
        origin: None,
        preview_prefix: None,
    }));
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "att-1".into(),
        },
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "streaming...".into(),
        replace: false,
        incomplete: false,
    }));
    store.pause();
    let paused = store.snapshot();
    assert_eq!(paused.availability, ConversationAvailability::Reconnecting);
    assert_eq!(paused.timeline.len(), 1);
    assert_eq!(paused.draft.as_deref(), Some("unsent draft"));
    assert!(paused.preview.is_empty());
    assert!(paused.composer.can_reconnect);

    let reconnected = store.begin_reconnect();
    assert!(reconnected.is_some());
    assert_eq!(store.snapshot().timeline.len(), 1);
    assert_eq!(store.snapshot().draft.as_deref(), Some("unsent draft"));
}

#[test]
fn user_message_commit_never_clears_assistant_live_preview() {
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::Preview {
        attempt: crate::conversation::AttemptRef {
            live_epoch: "epoch".into(),
            attempt_id: "att-1".into(),
        },
        block_id: "b1".into(),
        kind: crate::conversation::BlockKind::Text,
        text: "assistant typing".into(),
        replace: false,
        incomplete: false,
    }));
    let deltas = store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-user", "follow-up", MessageRole::User, 15),
        origin: None,
        preview_prefix: None,
    }));
    assert!(
        !deltas
            .iter()
            .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })),
        "user message commit must never clear assistant live preview"
    );
    assert_eq!(store.snapshot().preview.blocks.len(), 1);
}

#[test]
fn session_deleted_disables_reconnect_and_offline_disables_load_older() {
    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "session_deleted".into(),
    }));
    let deleted = store.snapshot();
    assert_eq!(
        deleted.availability,
        ConversationAvailability::SessionDeleted
    );
    assert!(!deleted.composer.can_reconnect);
    assert!(!deleted.history.can_load_older);
}

#[test]
fn queued_send_while_running_skips_optimistic_bubble_and_interrupt_guards_double_tap() {
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::State(
        crate::conversation::SessionState {
            session: None,
            live_epoch: "epoch".into(),
            revision: 1,
            history_head: "h1".into(),
            projection_id: "p1".into(),
            run_phase: crate::conversation::RunPhase::Running,
            approvals: vec![],
            approvals_loaded: true,
        },
    )));
    let _ = store.begin_send("queued item", 10, AppDeliveryChoice::Queue);
    assert!(
        store.snapshot().timeline.is_empty(),
        "queued send while running must not insert an optimistic bubble"
    );
    assert!(store.request_interrupt());
    assert!(store.snapshot().composer.interrupting);
    assert!(!store.snapshot().composer.can_interrupt);
    assert!(!store.request_interrupt());
}

#[test]
fn active_tool_label_and_question_can_cancel_projection() {
    let mut store = opened();
    store.apply_event(&conversation(ViewUpdate::ToolActivity(
        crate::conversation::ToolActivity {
            id: crate::conversation::ToolActivityId {
                call_id: "c1".into(),
            },
            name: "bash".into(),
            summary: Some("cargo test".into()),
            order: 1,
            state: crate::conversation::ToolState::Running,
            stages: vec![crate::conversation::ToolStage::Execution],
            progress: None,
            failure_code: None,
            result: Vec::new(),
            outcome: crate::conversation::ToolOutcome::Unspecified,
            attempt: Some(crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "att-1".into(),
            }),
            call_missing: false,
            questions: Vec::new(),
        },
    )));
    assert_eq!(
        store.snapshot().preview.active_tool_label.as_deref(),
        Some("cargo test")
    );

    let open_batch = crate::api::QuestionBatchInfo {
        session_id: "s1".into(),
        batch_id: "b-open".into(),
        source_epoch: "e1".into(),
        version: 1,
        digest: vec![1; 32],
        phase: "QUESTION_OPEN".into(),
        answerable: true,
        content_unavailable: false,
        questions: vec![],
    };
    let continued_batch = crate::api::QuestionBatchInfo {
        batch_id: "b-cont".into(),
        phase: "QUESTION_CONTINUED".into(),
        ..open_batch.clone()
    };
    store.seed_questions(crate::api::QuestionView::current(
        crate::api::QuestionStamp {
            observation_epoch: "e1".into(),
            revision: 1,
        },
        vec![open_batch, continued_batch],
    ));
    let batches = store.snapshot().questions.batches;
    assert!(batches[0].can_cancel);
    assert!(!batches[1].can_cancel);

    assert!(store.remove_question("b-open", 1));
    assert!(!store.remove_question("b-open", 1));
    assert_eq!(store.snapshot().questions.batches.len(), 1);
    assert_eq!(store.snapshot().questions.batches[0].batch_id, "b-cont");
}

#[test]
fn idle_state_clears_stale_preview_and_emits_preview_cleared() {
    let mut store = ConversationStore::default();
    let session = SessionRef {
        host_id: "h1".into(),
        session_id: "s1".into(),
    };
    store.open(&session);
    let _ = store.apply_view_update(
        &session,
        &ViewUpdate::Preview {
            attempt: crate::conversation::AttemptRef {
                live_epoch: "epoch".into(),
                attempt_id: "att-1".into(),
            },
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "partial".into(),
            replace: false,
            incomplete: true,
        },
    );
    assert!(store.snapshot().preview.incomplete);

    let deltas = store.apply_view_update(
        &session,
        &ViewUpdate::State(crate::conversation::SessionState {
            run_phase: RunPhase::Idle,
            ..Default::default()
        }),
    );
    assert!(!store.snapshot().running);
    assert_eq!(store.snapshot().preview, LivePreview::default());
    assert!(deltas
        .iter()
        .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));
}

#[test]
fn committed_attempt_end_waits_for_authoritative_idle_when_host_running() {
    let mut store = opened();
    let session = store.session.clone().unwrap();
    let _ = store.apply_view_update(
        &session,
        &ViewUpdate::State(crate::conversation::SessionState {
            run_phase: RunPhase::Running,
            ..Default::default()
        }),
    );
    let attempt = crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "step-1".into(),
    };
    let _ = store.apply_view_update(
        &session,
        &ViewUpdate::Preview {
            attempt: attempt.clone(),
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "Checking...".into(),
            replace: false,
            incomplete: false,
        },
    );
    let deltas = store.apply_view_update(
        &session,
        &ViewUpdate::AttemptEnded {
            attempt,
            outcome: crate::conversation::AttemptOutcome::Committed,
        },
    );
    assert!(
        store.snapshot().running,
        "a committed step must not flicker running off while Host State is Running"
    );
    assert!(store.snapshot().preview.is_empty());
    assert!(deltas
        .iter()
        .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));

    // Authoritative turn/end pushes State(Idle) and immediately ends running.
    let _ = store.apply_view_update(
        &session,
        &ViewUpdate::State(crate::conversation::SessionState {
            run_phase: RunPhase::Idle,
            ..Default::default()
        }),
    );
    assert!(!store.snapshot().running);
}

#[test]
fn committed_tool_call_owns_its_id_and_blocks_preview_reinsertion() {
    use crate::conversation::{
        content_block, AttemptRef, ContentBlock, ToolActivity, ToolActivityId, ToolOutcome,
        ToolState,
    };

    let make_tool = |call_id: &str,
                     summary: Option<&str>,
                     state: ToolState,
                     attempt: Option<AttemptRef>| ToolActivity {
        id: ToolActivityId {
            call_id: call_id.into(),
        },
        name: "bash".into(),
        summary: summary.map(str::to_owned),
        order: 1,
        state,
        stages: Vec::new(),
        progress: None,
        failure_code: None,
        result: Vec::new(),
        outcome: ToolOutcome::Unspecified,
        attempt,
        call_missing: false,
        questions: Vec::new(),
    };

    let mut store = opened();
    let session = store.session().expect("session").clone();
    let attempt = AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: "a-tool".into(),
    };

    let deltas = store.apply_view_update(
        &session,
        &ViewUpdate::ToolActivity(make_tool(
            "c1",
            Some("Tool completed"),
            ToolState::Running,
            Some(attempt.clone()),
        )),
    );
    assert!(matches!(
        &deltas[0],
        LiveDelta::ToolDelta { summary: None, call_id, .. } if call_id == "c1"
    ));
    assert_eq!(store.snapshot().preview.tools.len(), 1);

    let committed_tool = ConversationMessage {
        message_id: "tool-1".into(),
        role: MessageRole::Tool,
        blocks: vec![ContentBlock {
            block_id: "b1".into(),
            content: Some(content_block::Content::ToolActivity(make_tool(
                "c1",
                Some("ls -la"),
                ToolState::Succeeded,
                None,
            ))),
        }],
        authored_at_unix_ms: 100,
        delivery_id: None,
    };
    let deltas = store.apply_view_update(
        &session,
        &ViewUpdate::Message {
            message: committed_tool,
            origin: None,
            preview_prefix: None,
        },
    );
    assert!(!deltas
        .iter()
        .any(|delta| matches!(delta, LiveDelta::PreviewCleared { .. })));
    assert!(store.snapshot().preview.tools.is_empty());

    // Late ToolActivity for the committed call_id must not re-insert or emit ToolDelta.
    let late = store.apply_view_update(
        &session,
        &ViewUpdate::ToolActivity(make_tool(
            "c1",
            Some("late"),
            ToolState::Running,
            Some(attempt),
        )),
    );
    assert!(late.is_empty());
    assert!(store.snapshot().preview.tools.is_empty());
}

#[test]
fn overlapping_replacement_after_a_live_message_keeps_the_live_tail() {
    let mut store = opened();
    let session = store.session().expect("session").clone();
    let mut initial_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("older-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });

    // The live tail commits after the Host captured the next page but before
    // that page is applied.
    store.apply_view_update(
        &session,
        &ViewUpdate::Message {
            message: message("a2", "step-2", MessageRole::Assistant, 30),
            origin: None,
            preview_prefix: None,
        },
    );

    // A delayed overlapping tail page cannot prove `a2` stale.
    let mut tail_page = history_page(
        vec![message("a1", "step-1", MessageRole::Assistant, 20)],
        Some("tail-cursor"),
    );
    tail_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: tail_page,
        continuity: HistoryContinuity::Replacement,
    });

    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(
        ids,
        ["u1", "a1", "a2"],
        "an overlapping page must not wipe a message that committed after it was captured"
    );
}

#[test]
fn an_identical_overlapping_page_adopts_a_refreshed_continuation() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("old-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });

    // The reconnect page covers the exact same rows with a re-issued
    // cursor (fresh fixed cut). The window's oldest row is unchanged, so
    // the page's cursor describes the same next position and wins.
    let mut same_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("fresh-cursor"),
    );
    same_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: same_page,
        continuity: HistoryContinuity::Replacement,
    });

    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["u1", "a1"]);
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("fresh-cursor"),
        "an identical page's refreshed continuation must replace the old cut"
    );
}

#[test]
fn an_overlapping_complete_page_with_a_loaded_prefix_clears_paging_but_keeps_loaded_rows() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("p0", "earlier", MessageRole::User, 5),
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("prefix-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });

    // The Host now certifies the window is complete. Loaded prefix rows stay
    // visible (a replacement never evicts already-loaded rows), but the dead
    // continuation and has_more must go.
    let mut complete_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        None,
    );
    complete_page.projection = "proj-1".into();
    complete_page.complete = true;
    store.apply_history_snapshot(&HistorySnapshot {
        page: complete_page,
        continuity: HistoryContinuity::Replacement,
    });

    let snapshot = store.snapshot();
    let ids: Vec<String> = snapshot
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["p0", "u1", "a1"]);
    assert!(snapshot.history.complete);
    assert!(!snapshot.history.has_more);
    assert_eq!(store.history_continuation(), None);
}

#[test]
fn an_overlapping_complete_replacement_clears_stale_paging_state() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("older-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("older-cursor")
    );

    // A reconnect delivers the same window but now complete: the Host has
    // no older rows, so the previous continuation is dead. The replacement
    // page is authoritative for paging state even though it overlaps the
    // loaded rows and the timeline merge keeps them.
    let mut complete_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        None,
    );
    complete_page.projection = "proj-1".into();
    complete_page.complete = true;
    store.apply_history_snapshot(&HistorySnapshot {
        page: complete_page,
        continuity: HistoryContinuity::Replacement,
    });

    let snapshot = store.snapshot();
    assert!(
        snapshot.history.complete,
        "the page says the window is complete"
    );
    assert!(
        !snapshot.history.has_more,
        "a complete replacement page must clear the stale continuation"
    );
    assert!(
        !snapshot.history.can_load_older,
        "no load-older affordance may survive a complete page"
    );
    assert_eq!(store.history_continuation(), None);
}

#[test]
fn an_overlapping_replacement_that_adds_older_rows_adopts_the_page_continuation() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("old-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });

    // The reconnect page extends further back than the loaded window, so
    // its continuation points before the new oldest row. Keeping the old
    // cursor would request a page that overlaps messages already loaded.
    let mut wider_page = history_page(
        vec![
            message("p0", "earlier", MessageRole::User, 5),
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("new-cursor"),
    );
    wider_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: wider_page,
        continuity: HistoryContinuity::Replacement,
    });

    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["p0", "u1", "a1"]);
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("new-cursor"),
        "the merged window now starts at the page's oldest row, so its cursor wins"
    );
}

#[test]
fn an_overlapping_replacement_extending_behind_the_loaded_prefix_adopts_the_page_continuation() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("a1", "step-1", MessageRole::Assistant, 20),
            message("b1", "step-2", MessageRole::Assistant, 30),
            message("c1", "step-3", MessageRole::Assistant, 40),
        ],
        Some("prefix-cursor"),
    );
    initial_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    });

    // The reconnect page overlaps the loaded tail but reaches behind the
    // loaded prefix. The merged window's oldest row is now the page's
    // oldest, so the page's continuation is the only one that can advance
    // load-older without requesting rows already in the window.
    let mut wider_page = history_page(
        vec![
            message("p0", "earlier", MessageRole::User, 5),
            message("b1", "step-2", MessageRole::Assistant, 30),
            message("c1", "step-3", MessageRole::Assistant, 40),
        ],
        Some("page-cursor"),
    );
    wider_page.projection = "proj-1".into();
    store.apply_history_snapshot(&HistorySnapshot {
        page: wider_page,
        continuity: HistoryContinuity::Replacement,
    });

    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["p0", "a1", "b1", "c1"]);
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("page-cursor"),
        "a page that reaches behind the loaded prefix supersedes its cursor"
    );
}

#[test]
fn overlapping_replacement_page_preserves_loaded_prefix_and_continuation() {
    let mut store = opened();
    let mut initial_page = history_page(
        vec![
            message("u1", "question", MessageRole::User, 10),
            message("a1", "step-1", MessageRole::Assistant, 20),
        ],
        Some("older-cursor"),
    );
    initial_page.projection = "proj-1".into();
    let initial = HistorySnapshot {
        page: initial_page,
        continuity: HistoryContinuity::Replacement,
    };
    store.apply_history_snapshot(&initial);
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("older-cursor")
    );

    // A mid-turn reconnect delivers a fresh tail page that overlaps `a1`
    // and adds `a2`, with a newer continuation pointing after `u1`.
    let mut tail_page = history_page(
        vec![
            message("a1", "step-1", MessageRole::Assistant, 20),
            message("a2", "step-2", MessageRole::Assistant, 30),
        ],
        Some("tail-cursor"),
    );
    tail_page.projection = "proj-1".into();
    let reconnect_tail = HistorySnapshot {
        page: tail_page,
        continuity: HistoryContinuity::Replacement,
    };
    store.apply_history_snapshot(&reconnect_tail);

    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["u1", "a1", "a2"]);
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("older-cursor"),
        "merging at the tail must keep the earlier paging cursor"
    );

    // A new projection id must still perform a full replacement.
    let mut next_proj = history_page(
        vec![message("a2", "step-2", MessageRole::Assistant, 30)],
        None,
    );
    next_proj.projection = "proj-2".into();
    let new_projection = HistorySnapshot {
        page: next_proj,
        continuity: HistoryContinuity::Replacement,
    };
    store.apply_history_snapshot(&new_projection);
    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["a2"]);
    assert_eq!(store.history_continuation(), None);
}

// -- activity derivation -------------------------------------------------

fn question_view(answerable: bool, content_unavailable: bool) -> QuestionView {
    QuestionView::current(
        QuestionStamp {
            observation_epoch: "epoch".into(),
            revision: 1,
        },
        vec![QuestionBatchInfo {
            session_id: "session".into(),
            batch_id: "batch".into(),
            source_epoch: "epoch".into(),
            version: 1,
            digest: vec![1; 32],
            phase: "QUESTION_OPEN".into(),
            questions: vec![QuestionItemInfo {
                id: "q1".into(),
                question: "Continue?".into(),
                detail: None,
                header: None,
                options: vec![QuestionOptionInfo {
                    label: "Yes".into(),
                    description: None,
                }],
                multi_select: false,
                intent: None,
            }],
            answerable,
            content_unavailable,
        }],
    )
}

fn attempt(id: &str) -> crate::conversation::AttemptRef {
    crate::conversation::AttemptRef {
        live_epoch: "epoch".into(),
        attempt_id: id.into(),
    }
}

fn running_state() -> crate::conversation::SessionState {
    crate::conversation::SessionState {
        session: None,
        live_epoch: "epoch".into(),
        revision: 1,
        history_head: "h1".into(),
        projection_id: "p1".into(),
        run_phase: RunPhase::Running,
        approvals: Vec::new(),
        approvals_loaded: true,
    }
}

fn idle_state() -> crate::conversation::SessionState {
    crate::conversation::SessionState {
        run_phase: RunPhase::Idle,
        ..running_state()
    }
}

#[test]
fn activity_inputs_follow_the_fixed_priority_order() {
    let mut store = opened();
    store.mark_ready();
    // A ready session that never ran a turn is historically idle.
    assert_eq!(store.activity_inputs(), None);

    // 1. Actionable approvals win over everything else.
    store.apply_capabilities(None, true);
    store.seed_approvals(vec![approval_info(&approval())]);
    store.seed_questions(question_view(true, false));
    let inputs = store.activity_inputs().expect("approval input");
    assert_eq!(inputs.phase, SessionActivityPhase::AwaitingApproval);
    assert_eq!(inputs.pending_count, 1);

    // A resolved approval stops counting.
    store.replace_approvals(Vec::new());
    let inputs = store.activity_inputs().expect("question input");
    assert_eq!(inputs.phase, SessionActivityPhase::AwaitingQuestion);
    assert_eq!(inputs.pending_count, 1);

    // An unanswerable or unavailable batch does not count.
    store.seed_questions(question_view(false, false));
    let inputs = store.activity_inputs().expect("running input");
    assert_eq!(inputs.phase, SessionActivityPhase::Running);
    assert_eq!(inputs.pending_count, 0);
    store.seed_questions(question_view(true, true));
    assert_eq!(
        store.activity_inputs().expect("running input").phase,
        SessionActivityPhase::Running
    );
    store.replace_questions(question_view(true, false));

    // 2. Without attention input a running turn wins.
    store.replace_questions(QuestionView::current(
        QuestionStamp {
            observation_epoch: "epoch".into(),
            revision: 2,
        },
        Vec::new(),
    ));
    store.apply_capabilities(None, true);
    assert_eq!(
        store.activity_inputs().expect("running").phase,
        SessionActivityPhase::Running
    );

    // 3. Then the terminal phase of the last turn.
    store.apply_capabilities(None, false);
    store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
    let inputs = store.activity_inputs().expect("failed");
    assert_eq!(inputs.phase, SessionActivityPhase::Failed);
    assert_eq!(inputs.pending_count, 0);
    store.seed_last_turn_phase(Some(SessionActivityPhase::Completed));
    assert_eq!(
        store.activity_inputs().expect("completed").phase,
        SessionActivityPhase::Completed
    );
    store.seed_last_turn_phase(Some(SessionActivityPhase::Running));
    assert_eq!(
        store.activity_inputs(),
        None,
        "only terminal last-turn phases project activity"
    );
}

#[test]
fn activity_inputs_require_an_open_ready_conversation() {
    let mut store = ConversationStore::default();
    assert_eq!(store.activity_inputs(), None);
    store.open(&session());
    store.apply_capabilities(None, true);
    assert_eq!(
        store.activity_inputs(),
        None,
        "a loading conversation has no activity until it is ready"
    );
    store.mark_ready();
    assert_eq!(
        store.activity_inputs().expect("ready running").phase,
        SessionActivityPhase::Running
    );
    store.close();
    assert_eq!(store.activity_inputs(), None);
}

#[test]
fn terminal_turn_tracking_follows_attempt_outcomes() {
    // An attempt that ends outside an authoritative Host turn classifies
    // the turn immediately.
    let mut store = opened();
    store.mark_ready();
    let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
    assert_eq!(
        store.activity_inputs().expect("running").phase,
        SessionActivityPhase::Running
    );
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: attempt("a1"),
        outcome: AttemptOutcome::Interrupted,
    }));
    assert_eq!(
        store.activity_inputs().expect("failed").phase,
        SessionActivityPhase::Failed
    );

    for outcome in [
        AttemptOutcome::Committed,
        AttemptOutcome::Abandoned,
        AttemptOutcome::AttemptFailed,
    ] {
        let mut store = opened();
        store.mark_ready();
        let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt("a1"),
            outcome,
        }));
        let expected = if outcome == AttemptOutcome::Committed {
            SessionActivityPhase::Completed
        } else {
            SessionActivityPhase::Failed
        };
        assert_eq!(
            store.activity_inputs().expect("terminal").phase,
            expected,
            "outcome {outcome:?}"
        );
    }

    // An unspecified outcome leaves the phase unchanged.
    let mut store = opened();
    store.mark_ready();
    let _ = store.begin_send("work", 1, AppDeliveryChoice::Send);
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: attempt("a1"),
        outcome: AttemptOutcome::Unspecified,
    }));
    assert_eq!(store.activity_inputs(), None);
}

#[test]
fn an_authoritative_host_turn_completes_only_when_it_ends() {
    let mut store = opened();
    store.mark_ready();
    store.apply_event(&conversation(ViewUpdate::State(running_state())));
    // A committed step inside an authoritative Host turn is not the end.
    store.apply_event(&conversation(ViewUpdate::AttemptEnded {
        attempt: attempt("a1"),
        outcome: AttemptOutcome::Committed,
    }));
    assert_eq!(
        store.activity_inputs().expect("running").phase,
        SessionActivityPhase::Running
    );
    store.apply_event(&conversation(ViewUpdate::State(idle_state())));
    assert_eq!(
        store.activity_inputs().expect("completed").phase,
        SessionActivityPhase::Completed
    );

    // An explicit failure is never overwritten by the turn-end boundary.
    let mut store = opened();
    store.mark_ready();
    store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
    store.apply_event(&conversation(ViewUpdate::State(running_state())));
    store.apply_event(&conversation(ViewUpdate::State(idle_state())));
    assert_eq!(
        store.activity_inputs().expect("failed").phase,
        SessionActivityPhase::Failed
    );

    // A non-authoritative idle State writes no terminal phase.
    let mut store = opened();
    store.mark_ready();
    store.apply_event(&conversation(ViewUpdate::State(idle_state())));
    assert_eq!(store.activity_inputs(), None);
}

#[test]
fn open_close_and_a_new_send_clear_the_terminal_phase() {
    let mut store = opened();
    store.mark_ready();
    store.seed_last_turn_phase(Some(SessionActivityPhase::Completed));
    assert_eq!(
        store.activity_inputs().expect("completed").phase,
        SessionActivityPhase::Completed
    );
    // A queued submission waits behind the current turn and keeps the phase.
    let _ = store.begin_send("queued", 2, AppDeliveryChoice::Queue);
    assert_eq!(
        store.activity_inputs().expect("completed").phase,
        SessionActivityPhase::Completed
    );
    // A turn-starting submission clears it.
    let _ = store.begin_send("start", 3, AppDeliveryChoice::Send);
    assert_ne!(
        store.activity_inputs().map(|inputs| inputs.phase),
        Some(SessionActivityPhase::Completed)
    );
    store.seed_last_turn_phase(Some(SessionActivityPhase::Failed));
    store.close();
    assert_eq!(store.activity_inputs(), None);
    store.open(&session());
    store.mark_ready();
    assert_eq!(store.activity_inputs(), None);
}

#[test]
fn set_activity_round_trips_through_the_snapshot_and_bumps_only_on_change() {
    let mut store = opened();
    let projection = crate::app_state::snapshot::ActivityProjection {
        session: session(),
        route_key: "a".repeat(32),
        phase: SessionActivityPhase::Running,
        started_at_unix_ms: 1,
        updated_at_unix_ms: 2,
        pending_count: 0,
        title: "Release checklist".into(),
        workspace_label: None,
        host_label: "Host".into(),
        agent_label: None,
    };
    let before = store.revision();
    assert!(store.set_activity(Some(projection.clone())));
    assert_eq!(store.revision(), before + 1);
    assert_eq!(store.activity(), Some(&projection));
    assert_eq!(store.snapshot().activity, Some(projection.clone()));
    // The same value is not a transition.
    let revision = store.revision();
    assert!(!store.set_activity(Some(projection)));
    assert_eq!(store.revision(), revision);
    assert!(store.set_activity(None));
    assert_eq!(store.snapshot().activity, None);
    assert!(!store.set_activity(None));
}

#[test]
fn a_failed_turn_end_after_a_committed_step_reports_failed() {
    for turn_end_attempt in ["step-1", "step-2", "turn:1"] {
        let mut store = opened();
        store.mark_ready();
        store.apply_event(&conversation(ViewUpdate::State(running_state())));
        store.apply_event(&conversation(ViewUpdate::Preview {
            attempt: attempt("step-1"),
            block_id: "b1".into(),
            kind: crate::conversation::BlockKind::Text,
            text: "working".into(),
            replace: false,
            incomplete: false,
        }));
        store.apply_event(&conversation(ViewUpdate::Message {
            message: message("m-step", "working", MessageRole::Assistant, 10),
            origin: Some(attempt("step-1")),
            preview_prefix: None,
        }));
        // The turn fails after its committed step. The turn-end outcome can
        // carry the committed step's attempt id, the next attempt's id, or a
        // synthetic turn identity; all must end the turn as failed.
        store.apply_event(&conversation(ViewUpdate::AttemptEnded {
            attempt: attempt(turn_end_attempt),
            outcome: AttemptOutcome::Abandoned,
        }));
        store.apply_event(&conversation(ViewUpdate::State(idle_state())));
        assert_eq!(
            store.activity_inputs().expect("terminal activity").phase,
            SessionActivityPhase::Failed,
            "turn end {turn_end_attempt} after a committed step"
        );
        assert!(
            store.snapshot().preview.is_empty(),
            "preview cleared for {turn_end_attempt}"
        );
    }
}

#[test]
fn an_armed_deferred_stop_is_carried_across_a_conversation_switch() {
    let mut store = opened();
    let submitting = session();
    let other = SessionRef::new("host", "other");
    let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
    assert!(
        !store.request_interrupt(),
        "the queued send defers its stop"
    );
    store.open(&other);
    assert!(
        store.sends.is_empty(),
        "opening another conversation resets transient send rows"
    );
    assert!(
        !store.take_carried_deferred_stop(&other, Some(&client_id), None),
        "a carried stop belongs to the submitting session only"
    );
    assert!(
        store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
        "the proof still claims the stop of the submitting session"
    );
    assert!(
        !store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
        "a carried stop is claimed once"
    );
}

#[test]
fn a_carried_deferred_stop_matches_its_durable_operation_identity() {
    let mut store = opened();
    let submitting = session();
    let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
    store.set_send_operation_id(&client_id, "operation-1".into());
    assert!(!store.request_interrupt());
    store.open(&SessionRef::new("host", "other"));
    assert!(
        store.take_carried_deferred_stop(&submitting, None, Some("operation-1")),
        "a recovery proof claims the carried stop by durable operation id"
    );

    // A non-accepted proof discards its carried stop instead of leaving it
    // for a later unrelated proof.
    let second = store.begin_send("work", 2, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&SessionRef::new("host", "other"));
    store.discard_carried_deferred_stop(&submitting, Some(&second), None);
    assert!(!store.take_carried_deferred_stop(&submitting, Some(&second), None));
}

#[test]
fn closing_a_conversation_drops_carried_stops() {
    let mut store = opened();
    let submitting = session();
    let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&SessionRef::new("host", "other"));
    store.close();
    assert!(
        !store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
        "a closed conversation owns no carried stop"
    );
}

#[test]
fn begin_interrupt_clears_carried_stops_for_reopened_session_only() {
    let mut store = opened();
    let session_a = session();
    let session_b = SessionRef::new("host", "other");
    let send_a = store.begin_send("work a", 1, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&session_b);
    let send_b = store.begin_send("work b", 2, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&session_a);

    // A manual stop in reopened session A consumes session A's carried
    // stop so an old send receipt cannot fire a duplicate interrupt, while
    // leaving session B's carried stop intact.
    store.begin_interrupt();
    assert!(
        !store.take_carried_deferred_stop(&session_a, Some(&send_a), None),
        "manual stop must consume carried stops for the open session"
    );
    assert!(
        store.take_carried_deferred_stop(&session_b, Some(&send_b), None),
        "manual stop in session A must not clear session B's carried stop"
    );
}

#[test]
fn taking_carried_stop_while_submitting_session_is_open_begins_interrupt_once() {
    let mut store = opened();
    let submitting = session();
    let other = SessionRef::new("host", "other");
    let first = store.begin_send("first", 1, AppDeliveryChoice::Send);
    let second = store.begin_send("second", 2, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&other);
    store.open(&submitting);

    assert!(
        store.take_carried_deferred_stop(&submitting, Some(&first), None),
        "first proof claims the carried stop on the reopened session"
    );
    assert!(
        store.interrupting,
        "claiming a carried stop on the open session marks interrupting"
    );
    assert_eq!(
        store.command_status(),
        AppCommandStatus::Submitted,
        "claiming a carried stop on the open session moves banner to Submitted"
    );
    assert!(
        !store.take_carried_deferred_stop(&submitting, Some(&second), None),
        "a second carried stop for the same open session must not fire a duplicate interrupt"
    );
}

#[test]
fn reopened_session_live_commit_converges_carried_deferred_stop() {
    let mut store = opened();
    let submitting = session();
    let other = SessionRef::new("host", "other");
    let client_id = store.begin_send("work", 1, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&other);
    store.open(&submitting);
    assert!(store.sends.is_empty());

    assert!(
        !store.converge_send_after_live_commit(&client_id),
        "without a live commit, convergence must stay false"
    );

    let committed = message("m-live-1", "work", MessageRole::User, 10);
    store.apply_event(&conversation(ViewUpdate::Message {
        message: committed,
        origin: None,
        preview_prefix: None,
    }));

    assert!(
        store.converge_send_after_live_commit(&client_id),
        "live commit on reopened session must allow convergence even when sends is empty"
    );
    assert!(
        store.take_carried_deferred_stop(&submitting, Some(&client_id), None),
        "carried stop is claimed after reopened live-commit convergence"
    );
    assert!(store.interrupting);
    assert_eq!(store.command_status(), AppCommandStatus::Submitted);
}

#[test]
fn a_reopened_baseline_proves_a_carried_stop_only_from_a_newer_commit() {
    let mut store = opened();
    let submitting = session();
    let other = SessionRef::new("host", "other");
    store.apply_event(&conversation(ViewUpdate::Message {
        message: message("m-old", "work", MessageRole::User, 10),
        origin: None,
        preview_prefix: None,
    }));
    let client_id = store.begin_send("work", 20, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());
    store.open(&other);
    store.open(&submitting);
    assert!(store.sends.is_empty());
    let stale_generation = store.carried_deferred_stops[0]
        .origin_generation
        .wrapping_sub(1);
    assert!(
        !store.mark_carried_live_commit_for_session(
            &submitting,
            Some(stale_generation),
            None,
            Some("work"),
        ),
        "a live commit from a stale observation generation must not prove the carried stop"
    );

    // Reopening with only the older identical message must not prove the
    // in-flight send.
    store.apply_cached_history(&[message("m-old", "work", MessageRole::User, 10)]);
    assert!(
        !store.converge_send_after_live_commit(&client_id),
        "an older identical message must not prove the in-flight send"
    );

    // A commit after the carried baseline proves it.
    store.apply_cached_history(&[
        message("m-old", "work", MessageRole::User, 10),
        message("m-new", "work", MessageRole::User, 20),
    ]);
    assert!(
        store.converge_send_after_live_commit(&client_id),
        "a newer committed message must prove the carried send"
    );
}

#[test]
fn dead_sends_clear_deferred_stop_and_never_evict_live_carried_stops() {
    let mut store = opened();
    let live_session = session();
    let live_send = store.begin_send("live", 1, AppDeliveryChoice::Send);
    assert!(!store.request_interrupt());

    // Move the live stop into carried_deferred_stops by switching away.
    let other = SessionRef::new("host", "other");
    store.open(&other);

    // Create more than CARRIED_DEFERRED_STOPS failed and rejected sends
    // that each had a deferred stop armed before failing/rejecting.
    for i in 0..=CARRIED_DEFERRED_STOPS {
        let dead_fail =
            store.begin_send(&format!("fail-{i}"), 10 + i as i64, AppDeliveryChoice::Send);
        assert!(!store.request_interrupt());
        store.fail_send(&dead_fail, &AppError::from_code("conflict"));
        assert!(
            !store.sends[store.send_index(&dead_fail).expect("send")].interrupt_after_send,
            "terminal fail_send must clear interrupt_after_send"
        );

        let dead_reject = store.begin_send(
            &format!("reject-{i}"),
            100 + i as i64,
            AppDeliveryChoice::Send,
        );
        assert!(!store.request_interrupt());
        store.apply_send_receipt(
            &dead_reject,
            &CommandHandle {
                request_id: format!("req-{i}"),
                command_id: format!("cmd-{i}"),
                status: OnlineStatus::Rejected,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            },
        );
        assert!(
            !store.sends[store.send_index(&dead_reject).expect("send")].interrupt_after_send,
            "rejected send receipt must clear interrupt_after_send"
        );
    }

    // Switching again must not carry any of the dead sends or evict the
    // live carried stop.
    store.open(&SessionRef::new("host", "third"));
    assert!(
        store.take_carried_deferred_stop(&live_session, Some(&live_send), None),
        "dead failed/rejected sends must never evict a live carried stop"
    );
}

#[test]
fn attachment_paths_hydrate_from_the_attachment_cache() {
    use crate::conversation::content_block;
    let mut store = opened();
    let mut message = message("m-cached", "see image", MessageRole::User, 10);
    message.blocks = vec![
        crate::conversation::ContentBlock {
            block_id: "b-text".into(),
            content: Some(content_block::Content::Text(content_block::TextContent {
                text: "see image".into(),
            })),
        },
        crate::conversation::ContentBlock {
            block_id: "attachment-1".into(),
            content: Some(content_block::Content::Attachment(
                content_block::AttachmentContent {
                    media_type: "image/png".into(),
                    name: "shot.png".into(),
                    size: 42,
                    available: true,
                    attachment_ref: "ref-1".into(),
                    cache_key: "content-key".into(),
                    width: 10,
                    height: 20,
                },
            )),
        },
    ];
    store.apply_cached_history(&[message]);
    // Nothing resolved yet: the block stays idle.
    let timeline = store.snapshot().timeline;
    let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
        timeline[0].blocks.get(1).map(|block| &block.payload)
    else {
        panic!("attachment block");
    };
    assert_eq!(local_path, &None);

    let revision = store.revision();
    let resolved = "/cache/content-key.png".to_owned();
    let hydrate = |candidate: &str| (candidate == "content-key").then(|| resolved.clone());
    assert!(store.hydrate_attachment_paths(&session(), &hydrate));
    assert!(
        store.revision() > revision,
        "a hydrated block republishes the conversation"
    );
    let timeline = store.snapshot().timeline;
    let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
        timeline[0].blocks.get(1).map(|block| &block.payload)
    else {
        panic!("attachment block");
    };
    assert_eq!(local_path.as_deref(), Some("/cache/content-key.png"));
    // Idempotent: hydrating again with the same resolver changes nothing.
    let revision = store.revision();
    assert!(!store.hydrate_attachment_paths(&session(), &hydrate));
    assert_eq!(store.revision(), revision);
    // A resolver that no longer knows the copy clears the stale path.
    assert!(store.hydrate_attachment_paths(&session(), &|_| None));
    let timeline = store.snapshot().timeline;
    let Some(crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. }) =
        timeline[0].blocks.get(1).map(|block| &block.payload)
    else {
        panic!("attachment block");
    };
    assert_eq!(local_path, &None);
    // A different session never hydrates into an unopened conversation.
    let other = SessionRef::new("host", "other");
    assert!(!store.hydrate_attachment_paths(&other, &|_| Some("/cache/x".into())));
}

#[test]
fn tool_result_attachment_paths_hydrate_too() {
    let mut store = opened();
    let mut message = message("m-tool", "", MessageRole::Tool, 10);
    message.blocks = vec![crate::conversation::ContentBlock {
        block_id: "tool-1".into(),
        content: Some(crate::conversation::content_block::Content::ToolActivity(
            crate::conversation::ToolActivity {
                id: crate::conversation::ToolActivityId {
                    call_id: "call-1".into(),
                },
                name: "read_image".into(),
                summary: None,
                order: 1,
                state: crate::conversation::ToolState::Succeeded,
                stages: vec![crate::conversation::ToolStage::Settlement],
                progress: None,
                failure_code: None,
                result: vec![crate::conversation::ToolResultPart::Attachment(
                    crate::conversation::content_block::AttachmentContent {
                        media_type: "image/jpeg".into(),
                        name: "shot.jpg".into(),
                        size: 9,
                        available: true,
                        attachment_ref: "ref-tool".into(),
                        cache_key: "tool-key".into(),
                        width: 4,
                        height: 3,
                    },
                )],
                outcome: crate::conversation::ToolOutcome::Succeeded,
                attempt: None,
                call_missing: false,
                questions: Vec::new(),
            },
        )),
    }];
    store.apply_cached_history(&[message]);
    assert!(store.hydrate_attachment_paths(&session(), &|key| {
        (key == "tool-key").then(|| "/cache/tool-key.jpg".to_owned())
    }));
    let timeline = store.snapshot().timeline;
    let Some(crate::app_state::snapshot::BlockPayload::Tool { attachments, .. }) =
        timeline[0].blocks.first().map(|block| &block.payload)
    else {
        panic!("tool block");
    };
    assert_eq!(attachments.len(), 1);
    assert_eq!(
        attachments[0].local_path.as_deref(),
        Some("/cache/tool-key.jpg")
    );
    assert_eq!(attachments[0].cache_key, "tool-key");
}

// ------------------------------------------------------------------
// Phase 2: completion + draft attachments
// ------------------------------------------------------------------

fn command_item(id: &str, trigger: &str, skill: bool, instant: bool) -> AppCompletionItem {
    AppCompletionItem {
        id: id.to_owned(),
        title: trigger.to_owned(),
        subtitle: "desc".to_owned(),
        trigger_name: trigger.to_owned(),
        kind: if skill {
            crate::app_state::snapshot::AppCompletionItemKind::Skill
        } else {
            crate::app_state::snapshot::AppCompletionItemKind::Command
        },
        instant,
        path: None,
    }
}

fn remote_item(path: &str, directory: bool) -> AppCompletionItem {
    AppCompletionItem {
        id: path.to_owned(),
        title: path.rsplit('/').next().unwrap_or(path).to_owned(),
        subtitle: path.to_owned(),
        trigger_name: String::new(),
        kind: if directory {
            crate::app_state::snapshot::AppCompletionItemKind::RemoteDirectory
        } else {
            crate::app_state::snapshot::AppCompletionItemKind::RemoteFile
        },
        instant: false,
        path: Some(path.to_owned()),
    }
}

fn staged_upload(id: &str, path: &str, size: u64, image: bool) -> AppDraftLocalUpload {
    AppDraftLocalUpload {
        id: id.to_owned(),
        name: "file".to_owned(),
        media_type: if image { "image/png" } else { "text/plain" }.to_owned(),
        size_bytes: size,
        kind: if image {
            crate::app_state::snapshot::AppDraftLocalUploadKind::Photo
        } else {
            crate::app_state::snapshot::AppDraftLocalUploadKind::File
        },
        staging_path: path.to_owned(),
        thumbnail_path: None,
        upload_state: AppDraftUploadState::Staged,
        error: None,
    }
}

#[test]
fn composer_cursor_opens_filters_and_dismisses_completion() {
    let mut store = opened();
    let catalog = vec![
        command_item("review", "/review", true, false),
        command_item("compact", "/compact", false, true),
    ];
    store.update_composer(
        "/re".to_owned(),
        3,
        &catalog,
        true,
        AppCompletionStatus::Ready,
        Vec::new(),
    );
    let completion = store.snapshot().completion.expect("slash completion");
    assert_eq!(completion.trigger, AppCompletionTrigger::Slash);
    assert_eq!(completion.items.len(), 1);
    assert_eq!(completion.items[0].id, "review");
    assert_eq!(store.snapshot().draft.as_deref(), Some("/re"));

    // Plain text dismisses the popup and never reopens on a path.
    store.update_composer(
        "/Users/me".to_owned(),
        9,
        &catalog,
        true,
        AppCompletionStatus::Ready,
        Vec::new(),
    );
    assert!(store.snapshot().completion.is_none());

    // An `@` popup starts empty and accepts the bounded search result.
    store.update_composer(
        "see @re".to_owned(),
        7,
        &catalog,
        true,
        AppCompletionStatus::Loading,
        Vec::new(),
    );
    let completion = store.snapshot().completion.expect("at completion");
    assert_eq!(completion.trigger, AppCompletionTrigger::At);
    assert_eq!(completion.status, AppCompletionStatus::Loading);
    assert!(store.apply_completion_items(
        AppCompletionTrigger::At,
        "re",
        vec![remote_item("/work/README.md", false)],
        AppCompletionStatus::Ready,
    ));
    assert_eq!(store.snapshot().completion.expect("popup").items.len(), 1);
    // A stale query cannot repopulate the popup.
    assert!(!store.apply_completion_items(
        AppCompletionTrigger::At,
        "other",
        Vec::new(),
        AppCompletionStatus::Ready,
    ));
    assert!(store.dismiss_completion());
    assert!(!store.dismiss_completion());
}

#[test]
fn committing_a_skill_inserts_the_trigger_inline_in_the_draft() {
    let mut store = opened();
    let catalog = vec![command_item("review", "/review", true, false)];
    store.update_composer(
        "/re".to_owned(),
        3,
        &catalog,
        true,
        AppCompletionStatus::Ready,
        Vec::new(),
    );
    let commit = store
        .commit_completion("review", "Host")
        .expect("skill commit");
    assert!(matches!(commit, CompletionCommit::Skill { .. }));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.draft.as_deref(), Some("/review "));
    assert!(snapshot.completion.is_none());
}

#[test]
fn an_instant_command_commit_and_remote_ref_commit_project_their_payloads() {
    let mut store = opened();
    let catalog = vec![command_item("compact", "/compact", false, true)];
    store.update_composer(
        "/co".to_owned(),
        3,
        &catalog,
        true,
        AppCompletionStatus::Ready,
        Vec::new(),
    );
    let commit = store
        .commit_completion("compact", "Host")
        .expect("instant commit");
    assert!(matches!(commit, CompletionCommit::Instant { .. }));

    store.update_composer(
        "look @RE".to_owned(),
        8,
        &catalog,
        true,
        AppCompletionStatus::Ready,
        vec![remote_item("/work/README.md", false)],
    );
    let commit = store
        .commit_completion("/work/README.md", "Host")
        .expect("remote commit");
    assert!(matches!(commit, CompletionCommit::RemoteRef { .. }));
    let snapshot = store.snapshot();
    assert_eq!(snapshot.draft.as_deref(), Some("look @README.md "));
    assert!(snapshot.draft_remote_refs.is_empty());
    assert_eq!(snapshot.draft_inline_tokens.len(), 1);
    assert_eq!(
        store.commit_completion("missing", "Host"),
        None,
        "an unknown item id is a no-op"
    );
}

#[test]
fn staged_uploads_are_validated_replaced_and_removed() {
    let mut store = opened();
    store
        .stage_local_upload(
            "/tmp/a.png".to_owned(),
            "a.png".to_owned(),
            "image/png".to_owned(),
            1_024,
            crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            None,
        )
        .expect("stage image");
    assert_eq!(store.snapshot().draft_local_uploads.len(), 1);
    let id = store.snapshot().draft_local_uploads[0].id.clone();
    store
        .stage_local_upload(
            "/tmp/a.png".to_owned(),
            "renamed.png".to_owned(),
            "image/png".to_owned(),
            2_048,
            crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            None,
        )
        .expect("restage");
    let snapshot = store.snapshot();
    assert_eq!(snapshot.draft_local_uploads.len(), 1);
    assert_eq!(snapshot.draft_local_uploads[0].id, id);
    assert_eq!(snapshot.draft_local_uploads[0].name, "renamed.png");
    assert!(store.set_upload_state(&id, AppDraftUploadState::Failed, Some("timeout".to_owned())));
    assert!(!store.set_upload_state(&id, AppDraftUploadState::Failed, Some("timeout".to_owned())));
    assert!(store.remove_draft_item(&id));
    assert!(!store.remove_draft_item(&id));
    assert!(store.apply_remote_browser_refs(vec![
        AppDraftRemoteRef {
            id: "r1".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "a.rs".to_owned(),
            full_path: "/work/a.rs".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        },
        AppDraftRemoteRef {
            id: "r2".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "b.rs".to_owned(),
            full_path: "/work/b.rs".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        },
    ]));
    assert_eq!(store.snapshot().draft_remote_refs.len(), 2);
    // Unchecking one item replaces the draft remote reference set.
    assert!(store.apply_remote_browser_refs(vec![AppDraftRemoteRef {
        id: "r1".to_owned(),
        host_name: "Host".to_owned(),
        display_path: "a.rs".to_owned(),
        full_path: "/work/a.rs".to_owned(),
        kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
    }]));
    assert_eq!(store.snapshot().draft_remote_refs.len(), 1);
    // Unchecking all items clears draft_remote_refs cleanly.
    assert!(store.apply_remote_browser_refs(Vec::new()));
    assert!(store.snapshot().draft_remote_refs.is_empty());
    assert!(store
        .stage_local_upload(
            "/tmp/big.png".to_owned(),
            "big.png".to_owned(),
            "image/png".to_owned(),
            crate::api::MAX_ATTACHMENT_IMAGE_BYTES + 1,
            crate::app_state::snapshot::AppDraftLocalUploadKind::Photo,
            None,
        )
        .is_err());
}

#[test]
fn draft_documents_roundtrip_and_attachment_limits_are_enforced() {
    let mut store = opened();
    store.set_draft(Some("hello".to_owned()));
    store.apply_remote_refs(vec![AppDraftRemoteRef {
        id: "r1".to_owned(),
        host_name: "Host".to_owned(),
        display_path: "README.md".to_owned(),
        full_path: "/work/README.md".to_owned(),
        kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
    }]);
    let document = store.draft_document();
    assert_eq!(document.text, "hello");
    assert_eq!(document.remote_refs.len(), 1);

    let mut restored = opened();
    restored.apply_draft_document(document);
    let snapshot = restored.snapshot();
    assert_eq!(snapshot.draft.as_deref(), Some("hello"));
    assert_eq!(snapshot.draft_remote_refs.len(), 1);

    // A seeded payload is validated before submission.
    restored.seed_draft(
        Some("x".to_owned()),
        vec![staged_upload("u1", "/tmp/a", 1_024, false)],
        Vec::new(),
    );
    assert!(restored.validate_draft_attachments().is_ok());
    let mut too_many = opened();
    too_many.seed_draft(
        None,
        (0..crate::app_state::stores::draft_attachments::MAX_FILES)
            .map(|index| staged_upload(&format!("u{index}"), "/tmp/a", 1, false))
            .collect(),
        Vec::new(),
    );
    assert!(too_many.validate_draft_attachments().is_ok());
    too_many.apply_remote_refs(vec![AppDraftRemoteRef {
        id: "x".to_owned(),
        host_name: "Host".to_owned(),
        display_path: "x".to_owned(),
        full_path: String::new(),
        kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
    }]);
    assert!(too_many.validate_draft_attachments().is_ok());
}

#[test]
fn accepted_send_cleanup_clears_text_refs_and_uploads() {
    let mut store = opened();
    store.set_draft(Some("x".to_owned()));
    store.seed_draft(
        Some("x".to_owned()),
        vec![staged_upload("u1", "/tmp/a", 8, false)],
        vec![AppDraftRemoteRef {
            id: "r1".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "a".to_owned(),
            full_path: "/work/a".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }],
    );
    let cleared = store.clear_composer_after_accepted_send();
    assert_eq!(cleared.len(), 1);
    let snapshot = store.snapshot();
    assert!(snapshot.draft.is_none());
    assert!(snapshot.draft_local_uploads.is_empty());
    assert!(snapshot.draft_remote_refs.is_empty());
    assert!(store.clear_composer_after_accepted_send().is_empty());
}

#[test]
fn resend_payload_prefers_the_retained_send_and_falls_back_to_the_draft() {
    let mut store = opened();
    store.seed_draft(
        Some("draft".to_owned()),
        Vec::new(),
        vec![AppDraftRemoteRef {
            id: "r1".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "a".to_owned(),
            full_path: "/work/a".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }],
    );
    let id = store.begin_send("text", 1, AppDeliveryChoice::Send);
    let draft_payload = store.resend_attachments(None);
    assert_eq!(draft_payload.remote_refs.len(), 1);
    let retained = SendAttachments {
        local_uploads: Vec::new(),
        remote_refs: vec![AppDraftRemoteRef {
            id: "r2".to_owned(),
            host_name: "Host".to_owned(),
            display_path: "b".to_owned(),
            full_path: "/work/b".to_owned(),
            kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
        }],
    };
    store.set_send_attachments(&id, retained.clone());
    assert_eq!(store.resend_attachments(Some(&id)), retained);
    assert_eq!(store.send_attachments("missing"), None);
}
#[test]
fn answering_an_older_approval_version_does_not_swallow_the_superseding_prompt() {
    let mut store = opened();
    let mut superseded = approval();
    superseded.version = 2;
    store.apply_event(&conversation(ViewUpdate::State(state(
        true,
        vec![superseded],
    ))));
    let mut superseding = approval();
    superseding.version = 3;
    superseding.digest = vec![1; 32];
    store.apply_event(&conversation(ViewUpdate::State(state(
        true,
        vec![superseding],
    ))));
    assert_eq!(
        store
            .approval("approval-1")
            .map(|approval| approval.version),
        Some(3)
    );

    // The v2 decision settles after the Host re-asked with a new guard.
    assert!(store.remove_approval("approval-1", 2));
    assert!(
        store.approval("approval-1").is_some(),
        "a settled older version must not retire the superseding prompt"
    );
}

#[test]
fn answering_an_older_question_version_does_not_swallow_the_superseding_batch() {
    fn batch(version: u64) -> QuestionBatchInfo {
        QuestionBatchInfo {
            session_id: "session".into(),
            batch_id: "batch".into(),
            source_epoch: "epoch".into(),
            version,
            digest: vec![0; 32],
            phase: "QUESTION_OPEN".into(),
            questions: vec![QuestionItemInfo {
                id: "q1".into(),
                question: "Continue?".into(),
                detail: None,
                header: None,
                options: Vec::new(),
                multi_select: false,
                intent: None,
            }],
            answerable: true,
            content_unavailable: false,
        }
    }

    fn view(version: u64) -> QuestionView {
        QuestionView::current(
            QuestionStamp {
                observation_epoch: "epoch".into(),
                revision: 1,
            },
            vec![batch(version)],
        )
    }

    let mut store = opened();
    store.apply_event(&event(SessionEventPayload::Questions(view(1))));
    // The Host re-asks the same batch with a bumped version while the answer to
    // the first one is still in flight.
    store.apply_event(&event(SessionEventPayload::Questions(view(2))));
    assert_eq!(
        store.question_batch("batch").map(|batch| batch.version),
        Some(2)
    );

    // The v1 answer settles. It resolves v1 only; the v2 card is still open.
    assert!(store.remove_question("batch", 1));
    assert_eq!(
        store.snapshot().questions.batches.len(),
        1,
        "a settled older version must not retire the superseding batch"
    );

    // Every later authoritative delivery of v2 must keep it visible.
    store.apply_event(&event(SessionEventPayload::Questions(view(2))));
    assert_eq!(
        store.snapshot().questions.batches.len(),
        1,
        "the resolved marker must be scoped to the answered version"
    );
}

// -- BP-025: runtime uncertain sends must not swallow Stop / latch the gate --

fn bp025_uncertain_handle(request_id: &str, command_id: &str) -> CommandHandle {
    CommandHandle {
        request_id: request_id.into(),
        command_id: command_id.into(),
        status: OnlineStatus::Unknown,
        message_id: None,
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    }
}

#[test]
fn bp025_post_timeout_stop_dispatches_instead_of_being_swallowed() {
    for code in ["timeout", "unknown"] {
        let mut store = opened();
        let client = store.begin_send("hello", 10, AppDeliveryChoice::Send);
        assert!(store.snapshot().running);
        store.fail_send(&client, &AppError::from_code(code));
        assert_eq!(
            store.command_status(),
            AppCommandStatus::Uncertain,
            "{code}: a nonterminal send failure stays uncertain"
        );
        assert_eq!(
            store.snapshot().timeline[0].state,
            ItemState::Uncertain,
            "{code}: the optimistic bubble shows uncertain"
        );
        assert!(
            store.request_interrupt(),
            "{code}: a Stop after a runtime send failure must dispatch a real interrupt, \
             not defer against an unknown-outcome send"
        );
        assert!(
            store.snapshot().composer.interrupting,
            "{code}: the dispatched stop must project as interrupting"
        );
        assert!(
            !store.deferred_interrupt_ready(),
            "{code}: a directly dispatched stop is no longer deferred"
        );
    }
}

#[test]
fn bp025_runtime_uncertain_receipt_stop_dispatches_instead_of_being_swallowed() {
    let mut store = opened();
    let client = store.begin_send("maybe", 10, AppDeliveryChoice::Send);
    store.apply_send_receipt(
        &client,
        &bp025_uncertain_handle("req-unknown", "cmd-unknown"),
    );
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
    assert_eq!(store.snapshot().timeline[0].state, ItemState::Uncertain);
    assert!(
        store.request_interrupt(),
        "a Stop after an uncertain command receipt must dispatch a real interrupt, \
         not defer against the unresolved send"
    );
    assert!(store.snapshot().composer.interrupting);
}

#[test]
fn bp025_runtime_uncertain_sends_do_not_latch_the_gate_for_the_next_send() {
    let mut store = opened();
    let timed_out = store.begin_send("first", 10, AppDeliveryChoice::Send);
    store.fail_send(&timed_out, &AppError::from_code("timeout"));
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
    let uncertain = store.begin_send("second", 11, AppDeliveryChoice::Send);
    store.apply_send_receipt(
        &uncertain,
        &bp025_uncertain_handle("req-second", "cmd-second"),
    );
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);

    // A later in-flight send still owns its own deferred stop.
    let next = store.begin_send("third", 12, AppDeliveryChoice::Send);
    assert!(
        !store.request_interrupt(),
        "the in-flight third send must still defer the stop until its receipt"
    );
    assert!(
        !store.deferred_interrupt_ready(),
        "the deferred stop waits for accepted proof of the in-flight send"
    );
    store.apply_send_receipt(&next, &command_handle("cmd-next", OnlineStatus::Succeeded));
    assert!(
        store.deferred_interrupt_ready(),
        "earlier runtime-uncertain sends must not latch the deferred-stop gate once the \
         in-flight send is accepted"
    );
    assert!(
        store.claim_deferred_interrupt(),
        "the accepted proof must claim the deferred stop exactly once"
    );
    assert!(!store.claim_deferred_interrupt());
    assert!(store.snapshot().composer.interrupting);
}

#[test]
fn bp025_pre_timeout_stop_stays_claimable_once_a_timed_out_send_is_proven_accepted() {
    let mut store = opened();
    let client = store.begin_send("hello", 10, AppDeliveryChoice::Send);
    assert!(
        !store.request_interrupt(),
        "a stop while the send RPC is still in flight is deferred"
    );
    store.fail_send(&client, &AppError::from_code("timeout"));
    assert_eq!(store.command_status(), AppCommandStatus::Uncertain);
    assert!(
        !store.deferred_interrupt_ready(),
        "the pre-timeout stop is not dispatched until the send is proven accepted"
    );
    store.apply_send_receipt(
        &client,
        &command_handle("cmd-accepted", OnlineStatus::Succeeded),
    );
    assert!(
        store.deferred_interrupt_ready(),
        "an accepted proof landing after the timeout must make the pre-armed stop claimable"
    );
    assert!(store.claim_deferred_interrupt());
    assert!(!store.claim_deferred_interrupt());
    assert!(store.snapshot().composer.interrupting);
}

// -- BP-026: authoritative baseline coverage for outbox newness proof -------

fn bp026_complete_online_page(
    messages: Vec<ConversationMessage>,
    continuation: Option<&str>,
) -> HistorySnapshot {
    let mut page = history_page(messages, continuation);
    page.projection = "p".into();
    page.complete = true;
    HistorySnapshot {
        page,
        continuity: HistoryContinuity::Replacement,
    }
}

#[test]
fn bp026_cached_history_baseline_is_never_complete() {
    let mut store = opened();
    store.apply_cached_history(&[
        message("u1", "one", MessageRole::User, 10),
        message("u2", "two", MessageRole::User, 20),
    ]);
    let (ids, complete) = store
        .baseline_user_messages()
        .expect("cached history installs a baseline");
    assert_eq!(ids, ["u1", "u2"]);
    assert!(
        !complete,
        "a device-local cache subset cannot prove that no older history exists"
    );
}

#[test]
fn bp026_bounded_latest_online_page_baseline_is_incomplete() {
    let mut store = opened();
    let page = history_page(
        vec![
            message("u1", "one", MessageRole::User, 10),
            message("u2", "two", MessageRole::User, 20),
        ],
        Some("older-page"),
    );
    store.apply_history_snapshot(&HistorySnapshot {
        page,
        continuity: HistoryContinuity::Replacement,
    });
    let (ids, complete) = store
        .baseline_user_messages()
        .expect("online page installs a baseline");
    assert_eq!(ids, ["u1", "u2"]);
    assert!(
        !complete,
        "a bounded latest page with unloaded older history is not a complete baseline"
    );
}

#[test]
fn bp026_complete_online_page_baseline_is_complete() {
    let mut store = opened();
    store.apply_history_snapshot(&bp026_complete_online_page(
        vec![
            message("u1", "one", MessageRole::User, 10),
            message("u2", "two", MessageRole::User, 20),
        ],
        None,
    ));
    let (ids, complete) = store
        .baseline_user_messages()
        .expect("complete online page installs a baseline");
    assert_eq!(ids, ["u1", "u2"]);
    assert!(
        complete,
        "a complete online history view with no lower-bound truncation is an authoritative baseline"
    );
}

#[test]
fn bp026_online_complete_snapshot_after_cached_paint_restores_complete_baseline() {
    let mut store = opened();
    store.apply_cached_history(&[
        message("u1", "one", MessageRole::User, 10),
        message("u2", "two", MessageRole::User, 20),
    ]);
    let (_, cached_complete) = store.baseline_user_messages().expect("cached baseline");
    assert!(
        !cached_complete,
        "the cache paint alone is a partial baseline"
    );
    store.apply_history_snapshot(&bp026_complete_online_page(
        vec![
            message("u1", "one", MessageRole::User, 10),
            message("u2", "two", MessageRole::User, 20),
        ],
        None,
    ));
    let (_, complete) = store
        .baseline_user_messages()
        .expect("online baseline supersedes the cache");
    assert!(
        complete,
        "an authoritative complete online view must restore a complete baseline after the partial cache paint"
    );
}

#[test]
fn bp026_loading_older_pages_to_the_oldest_makes_the_window_complete() {
    let mut store = opened();
    store.apply_history_snapshot(&HistorySnapshot {
        page: history_page(
            vec![
                message("u2", "two", MessageRole::User, 20),
                message("u3", "three", MessageRole::User, 30),
            ],
            Some("older-page"),
        ),
        continuity: HistoryContinuity::Replacement,
    });
    let (_, partial) = store.baseline_user_messages().expect("partial baseline");
    assert!(!partial, "the first bounded page is incomplete");
    let token = store.begin_older_history();
    let mut older = history_page(
        vec![
            message("u0", "zero", MessageRole::User, 5),
            message("u1", "one", MessageRole::User, 10),
        ],
        None,
    );
    older.complete = true;
    assert!(
        store.apply_older_page(token, &older),
        "the older page must apply to the current window"
    );
    let (_, complete) = store
        .baseline_user_messages()
        .expect("complete baseline after loading the oldest page");
    assert!(
        complete,
        "once older paging reaches the oldest page, the visible window again covers complete history"
    );
}

// -- BP-027: the older-history request slot is the single-flight authority ----

fn bp027_live_state_event() -> SessionEvent {
    conversation(ViewUpdate::State(state(false, Vec::new())))
}

fn bp027_partial_page(ids: &[(&str, i64)], continuation: &str) -> HistorySnapshot {
    HistorySnapshot {
        page: history_page(
            ids.iter()
                .map(|(id, at)| message(id, "body", MessageRole::User, *at))
                .collect(),
            Some(continuation),
        ),
        continuity: HistoryContinuity::Replacement,
    }
}

#[test]
fn bp027_history_unavailable_does_not_release_a_pending_older_request() {
    let mut store = opened();
    store.apply_history_snapshot(&bp027_partial_page(&[("m2", 20), ("m3", 30)], "older-page"));
    assert!(store.snapshot().history.can_load_older);
    let token = store.begin_older_history();
    assert!(store.older_history_in_flight());

    // Transport blip while the older-page read is in flight: the cached
    // timeline is retained and the spinner is cleared.
    store.apply_event(&event(SessionEventPayload::HistoryUnavailable {
        code: "host_offline".into(),
    }));
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::HostOffline
    );
    assert!(!store.snapshot().history.loading);
    assert!(
        store.older_history_in_flight(),
        "clearing history.loading on HistoryUnavailable must not release the pending older-page slot"
    );
    assert!(
        !store.snapshot().history.can_load_older,
        "an unavailable conversation must not advertise load-older"
    );

    // Live traffic restores the conversation while the original read is still
    // pending. The slot still owns single-flight, so no second read can start.
    store.apply_event(&bp027_live_state_event());
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::Live
    );
    assert!(store.older_history_in_flight());
    assert!(
        !store.snapshot().history.can_load_older,
        "while the original request owns the slot, load-older must stay unadvertised so a second read cannot drop its page"
    );

    // The original response finally lands on the unchanged window and applies.
    let page = history_page(
        vec![
            message("m0", "body", MessageRole::User, 0),
            message("m1", "body", MessageRole::User, 10),
        ],
        Some("oldest-page"),
    );
    assert!(
        store.apply_older_page(token, &page),
        "the original response must still be accepted for the window it was bound to"
    );
    assert!(!store.older_history_in_flight());
    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["m0", "m1", "m2", "m3"]);
    assert!(
        store.snapshot().history.can_load_older,
        "after the response lands, the next older page is actionable again"
    );
}

#[test]
fn bp027_mark_unavailable_keeps_the_pending_older_request_authoritative() {
    let mut store = opened();
    store.apply_history_snapshot(&bp027_partial_page(&[("m2", 20), ("m3", 30)], "older-page"));
    let token = store.begin_older_history();
    store.mark_unavailable(
        ConversationAvailability::HostOffline,
        AppError::from_code("host_offline"),
    );
    assert!(
        store.older_history_in_flight(),
        "mark_unavailable clearing history.loading must not release the pending older-page slot"
    );
    assert!(!store.snapshot().history.loading);

    store.apply_event(&bp027_live_state_event());
    assert_eq!(
        store.snapshot().availability,
        ConversationAvailability::Live
    );
    assert!(store.older_history_in_flight());
    assert!(!store.snapshot().history.can_load_older);
    let page = history_page(
        vec![
            message("m0", "body", MessageRole::User, 0),
            message("m1", "body", MessageRole::User, 10),
        ],
        None,
    );
    assert!(
        store.apply_older_page(token, &page),
        "the pending read still resolves the unchanged window"
    );
    assert!(!store.older_history_in_flight());
    assert!(!store.snapshot().history.loading);
}

#[test]
fn bp027_stale_older_page_cannot_drop_a_newer_requests_page_or_loading() {
    let mut store = opened();
    store.apply_history_snapshot(&bp027_partial_page(&[("m30", 30), ("m31", 31)], "c30"));
    let stale = store.begin_older_history();

    // A replacement window invalidates the first request. The user then starts
    // a fresh Load earlier against the new window.
    store.apply_history_snapshot(&bp027_partial_page(&[("m60", 60), ("m61", 61)], "c60"));
    assert!(!store.older_history_in_flight());
    let fresh = store.begin_older_history();
    assert!(store.older_history_in_flight());
    assert!(store.snapshot().history.loading);

    // The old response races in after the newer request began.
    let stale_page = history_page(
        vec![message("m10", "body", MessageRole::User, 10)],
        Some("c10"),
    );
    assert!(
        !store.apply_older_page(stale, &stale_page),
        "a stale token no longer owns the slot and its page must be ignored"
    );
    assert!(
        store.older_history_in_flight(),
        "the stale response must not clear the newer request's slot"
    );
    assert!(
        store.snapshot().history.loading,
        "the stale response must not clear the newer request's spinner"
    );
    assert_eq!(
        store.history_continuation().as_deref(),
        Some("c60"),
        "the stale page must not advance the newer request's window"
    );

    let fresh_page = history_page(
        vec![message("m50", "body", MessageRole::User, 50)],
        Some("c50"),
    );
    assert!(
        store.apply_older_page(fresh, &fresh_page),
        "the newer request still owns the window and must apply its own page"
    );
    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["m50", "m60", "m61"]);
    assert!(!store.snapshot().history.loading);
    assert!(!store.older_history_in_flight());
    assert!(store.snapshot().history.error.is_none());
}

#[test]
fn bp027_stale_older_failure_cannot_drop_a_newer_requests_page_or_loading() {
    let mut store = opened();
    store.apply_history_snapshot(&bp027_partial_page(&[("m30", 30), ("m31", 31)], "c30"));
    let stale = store.begin_older_history();
    store.apply_history_snapshot(&bp027_partial_page(&[("m60", 60), ("m61", 61)], "c60"));
    let fresh = store.begin_older_history();

    assert!(
        !store.fail_older_history(stale, AppError::from_code("timeout")),
        "a stale failure no longer owns the slot and must not report as applied"
    );
    assert!(
        store.older_history_in_flight(),
        "the stale failure must not clear the newer request's slot"
    );
    assert!(
        store.snapshot().history.loading,
        "the stale failure must not clear the newer request's spinner"
    );
    assert!(
        store.snapshot().history.error.is_none(),
        "a stale failure must not surface over the newer in-flight request"
    );

    let fresh_page = history_page(
        vec![message("m50", "body", MessageRole::User, 50)],
        Some("c50"),
    );
    assert!(
        store.apply_older_page(fresh, &fresh_page),
        "the newer request must still apply its own page after a stale failure"
    );
    let ids: Vec<String> = store
        .snapshot()
        .timeline
        .into_iter()
        .map(|item| item.item_id)
        .collect();
    assert_eq!(ids, ["m50", "m60", "m61"]);
    assert!(!store.snapshot().history.loading);
    assert!(!store.snapshot().history.error.is_some());
}

// overlapping queue rollbacks must commute for Promote and mixed
// Edit/Remove refusals, in whichever order the Host responses settle.

fn bp133_queued_texts(store: &ConversationStore) -> Vec<String> {
    store
        .snapshot()
        .queue
        .expect("queue")
        .items
        .iter()
        .map(|item| item.text.clone())
        .collect()
}

#[test]
fn bp133_overlapping_promote_rollbacks_restore_original_order_in_fifo_and_lifo() {
    for settle_second_first in [false, true] {
        let mut store = queued_store(&["a", "b", "c"]);
        let first = store.begin_queue_mutation("c", PendingQueueAction::Promote, "");
        assert_eq!(
            queued_ids(&store),
            ["c", "a", "b"],
            "promoting c projects immediately"
        );
        let second = store.begin_queue_mutation("b", PendingQueueAction::Promote, "");
        assert_eq!(
            queued_ids(&store),
            ["b", "c", "a"],
            "promoting b while c's promotion is pending folds on the current order"
        );

        if settle_second_first {
            assert!(store.rollback_queue_mutation(second));
            assert_eq!(
                queued_ids(&store),
                ["c", "a", "b"],
                "only the refused b promotion is undone"
            );
            assert!(store.rollback_queue_mutation(first));
        } else {
            assert!(store.rollback_queue_mutation(first));
            assert_eq!(
                queued_ids(&store),
                ["b", "a", "c"],
                "after c's refusal is undone, b's still-pending promotion stays projected"
            );
            assert!(store.rollback_queue_mutation(second));
        }
        assert_eq!(
            queued_ids(&store),
            ["a", "b", "c"],
            "settle_second_first={settle_second_first}: both refused promotions restore the original order"
        );
    }
}

#[test]
fn bp133_mixed_promote_and_remove_rollbacks_restore_original_order_in_fifo_and_lifo() {
    for settle_second_first in [false, true] {
        // Promote("c") then Remove("b").
        let mut store = queued_store(&["a", "b", "c"]);
        let first = store.begin_queue_mutation("c", PendingQueueAction::Promote, "");
        assert_eq!(queued_ids(&store), ["c", "a", "b"]);
        let second = store.begin_queue_mutation("b", PendingQueueAction::Remove, "");
        assert_eq!(queued_ids(&store), ["c", "a"]);
        if settle_second_first {
            assert!(store.rollback_queue_mutation(second));
            assert_eq!(queued_ids(&store), ["c", "a", "b"]);
            assert!(store.rollback_queue_mutation(first));
        } else {
            assert!(store.rollback_queue_mutation(first));
            assert_eq!(
                queued_ids(&store),
                ["a", "c"],
                "after c's refusal is undone, b's pending removal keeps b hidden"
            );
            assert!(store.rollback_queue_mutation(second));
        }
        assert_eq!(
            queued_ids(&store),
            ["a", "b", "c"],
            "promote-then-remove settle_second_first={settle_second_first}"
        );

        // Remove("b") then Promote("c").
        let mut store = queued_store(&["a", "b", "c"]);
        let first = store.begin_queue_mutation("b", PendingQueueAction::Remove, "");
        assert_eq!(queued_ids(&store), ["a", "c"]);
        let second = store.begin_queue_mutation("c", PendingQueueAction::Promote, "");
        assert_eq!(queued_ids(&store), ["c", "a"]);
        if settle_second_first {
            assert!(store.rollback_queue_mutation(second));
            assert_eq!(queued_ids(&store), ["a", "c"]);
            assert!(store.rollback_queue_mutation(first));
        } else {
            assert!(store.rollback_queue_mutation(first));
            assert_eq!(
                queued_ids(&store),
                ["c", "a", "b"],
                "after b's refusal is undone, c's pending promotion stays projected"
            );
            assert!(store.rollback_queue_mutation(second));
        }
        assert_eq!(
            queued_ids(&store),
            ["a", "b", "c"],
            "remove-then-promote settle_second_first={settle_second_first}"
        );
    }
}

#[test]
fn bp133_mixed_edit_and_remove_rollbacks_restore_original_text_in_fifo_and_lifo() {
    for settle_second_first in [false, true] {
        let mut store = queued_store(&["a", "b", "c"]);
        let first = store.begin_queue_mutation("b", PendingQueueAction::Edit, "EDITED");
        assert_eq!(bp133_queued_texts(&store), ["a", "EDITED", "c"]);
        let second = store.begin_queue_mutation("b", PendingQueueAction::Remove, "");
        assert_eq!(bp133_queued_texts(&store), ["a", "c"]);
        if settle_second_first {
            assert!(store.rollback_queue_mutation(second));
            assert_eq!(
                bp133_queued_texts(&store),
                ["a", "EDITED", "c"],
                "b's refused removal restores the pending edited text while the edit is still pending"
            );
            assert!(store.rollback_queue_mutation(first));
        } else {
            assert!(store.rollback_queue_mutation(first));
            assert_eq!(
                bp133_queued_texts(&store),
                ["a", "c"],
                "undoing the edit while b's removal is still pending leaves b hidden"
            );
            assert!(store.rollback_queue_mutation(second));
        }
        assert_eq!(
            bp133_queued_texts(&store),
            ["a", "b", "c"],
            "settle_second_first={settle_second_first}: refused edit and removal restore the original text"
        );
        assert_eq!(queued_ids(&store), ["a", "b", "c"]);
    }
}

#[test]
fn bp133_accepted_then_refused_overlap_keeps_the_accepted_effect() {
    // The first mutation was accepted by the Host (it stays projected until
    // the authoritative follow-up read settles it); the second is refused.
    let mut store = queued_store(&["a", "b", "c"]);
    let _accepted = store.begin_queue_mutation("a", PendingQueueAction::Remove, "");
    assert_eq!(queued_ids(&store), ["b", "c"]);
    let refused = store.begin_queue_mutation("c", PendingQueueAction::Promote, "");
    assert_eq!(queued_ids(&store), ["c", "b"]);
    assert!(store.rollback_queue_mutation(refused));
    assert_eq!(
        queued_ids(&store),
        ["b", "c"],
        "undoing the refused promotion keeps the accepted removal folded in"
    );
    // A later authoritative read supersedes every pending projection.
    let token = store.begin_queue();
    store.apply_queue(
        token,
        &PendingQueue {
            session_id: "session".into(),
            available: true,
            running: false,
            items: vec![PendingQueueItem {
                item_id: "c".into(),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: None,
                blocks: vec![PendingQueueBlock::Text { text: "c".into() }],
                actions: Vec::new(),
            }],
        },
    );
    assert_eq!(queued_ids(&store), ["c"]);
}
