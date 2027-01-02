use super::*;
use crate::app_state::backend::CoreBackend;
use crate::app_state::scenario::{scenario_attempt, ScenarioBackend};
use crate::app_state::snapshot::{
    AccessState, AppExportOutcome, AttentionSessionTarget, ConversationSnapshot, CreateSessionView,
    ItemRole, ItemState, LoadStatus, MutationStatus, PairingFailure, QueueItemAction, QuotaState,
    SessionStatus, ShellSnapshot, TransferState,
};
use crate::conversation::{RunPhase, SessionState, ViewUpdate};
use std::time::Duration;

fn all(controller: &AppController) -> crate::app_state::snapshot::AllStoresSnapshot {
    match controller.snapshot(StoreScope::All) {
        StoreSnapshot::All(snapshot) => snapshot,
        other => panic!("unexpected snapshot {other:?}"),
    }
}

fn conversation(controller: &AppController) -> ConversationSnapshot {
    all(controller).conversation
}

fn shell(controller: &AppController) -> ShellSnapshot {
    all(controller).shell
}

fn pairing(controller: &AppController) -> crate::app_state::snapshot::PairingSnapshot {
    shell(controller).pairing
}

/// Wait for a pairing projection without advancing virtual time.
async fn wait_pairing(
    controller: &AppController,
    predicate: impl Fn(&crate::app_state::snapshot::PairingSnapshot) -> bool,
) -> crate::app_state::snapshot::PairingSnapshot {
    for _ in 0..10_000 {
        let snapshot = pairing(controller);
        if predicate(&snapshot) {
            return snapshot;
        }
        tokio::task::yield_now().await;
    }
    panic!("pairing state did not settle: {:?}", pairing(controller));
}

async fn wait_until(controller: &AppController, predicate: impl Fn(&AppController) -> bool) {
    for _ in 0..400 {
        if predicate(controller) {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("condition was not met before the deadline");
}

fn scenario_controller_with_behavior(
    id: &str,
    behavior: crate::app_state::scenario::ScenarioBehavior,
) -> AppController {
    let scenario = crate::app_state::scenario::scenario_by_id(id).expect("scenario");
    let backend = Arc::new(ScenarioBackend::new_with_behavior(
        scenario.clone(),
        behavior,
    ));
    let controller = AppController::with_parts(
        backend,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some(id.to_owned()),
    );
    controller.seed(&scenario);
    controller
}

fn scenario_controller(id: &str) -> (AppController, Arc<ScenarioBackend>) {
    let scenario = crate::app_state::scenario::scenario_by_id(id).expect("scenario");
    let backend = Arc::new(ScenarioBackend::new(scenario.clone()));
    let controller = AppController::with_parts(
        backend.clone(),
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some(id.to_owned()),
    );
    controller.seed(&scenario);
    (controller, backend)
}

#[tokio::test]
async fn scenario_seeds_every_store_before_the_first_dispatch() {
    let controller = AppController::for_scenario("conversation.idle-ready").expect("controller");
    assert_eq!(controller.scenario_id(), Some("conversation.idle-ready"));
    let snapshot = all(&controller);
    assert_eq!(
        snapshot.shell.auth,
        crate::app_state::snapshot::AuthState::Paired
    );
    assert_eq!(snapshot.shell.hosts.len(), 1);
    assert_eq!(snapshot.session_list.rows.len(), 2);
    assert_eq!(snapshot.conversation.timeline.len(), 2);
    assert_eq!(snapshot.conversation.approvals.len(), 1);
    assert_eq!(snapshot.conversation.questions.batches.len(), 1);
    assert!(snapshot.conversation.composer.can_send);
    assert_eq!(
        snapshot.conversation.delivery.selected,
        Some(AppDeliveryChoice::Queue)
    );
    let management = snapshot.session_management;
    assert!(management.catalog.is_some());
    assert_eq!(
        management
            .picker
            .expect("picker")
            .effective
            .expect("badge")
            .effort
            .as_deref(),
        Some("high")
    );
    assert_eq!(controller.now_unix_ms(), 1_700_000_500_000);
}

#[test]
fn unknown_scenarios_report_a_stable_code() {
    let error = AppController::for_scenario("nope").err().expect("error");
    assert_eq!(error.code, ErrorCode::UnknownScenario);
}

#[tokio::test]
async fn observer_receives_structural_snapshots() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let seen = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&seen);
    let handle = controller.subscribe(Arc::new(move |event: AppEvent| {
        sink.lock().expect("seen").push(event);
    }));
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh");
    let events = seen.lock().expect("seen");
    assert!(events
        .iter()
        .any(|event| matches!(event, AppEvent::Snapshot(StoreSnapshot::Shell(_)))));
    drop(events);
    assert!(controller.unsubscribe(handle));
}

#[tokio::test]
async fn scoped_dispatch_reaches_the_open_conversation() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let conversation = all(&controller).conversation;
    let open = conversation
        .session
        .expect("scenario seeds an open conversation");
    let generation = conversation.generation;

    controller
        .dispatch_scoped(&open, generation, AppAction::Interrupt)
        .await
        .expect("scoped interrupt for the open conversation");

    let conversation = all(&controller).conversation;
    assert_eq!(conversation.session, Some(open));
    assert_eq!(
        conversation.command.status,
        crate::app_state::snapshot::AppCommandStatus::Settled,
        "the scoped action reaches the open conversation's normal interrupt path"
    );
}

#[tokio::test]
async fn scoped_dispatch_for_another_session_is_rejected_without_commanding() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let before = all(&controller).conversation;
    let open = before
        .session
        .clone()
        .expect("scenario seeds an open conversation");
    let generation = before.generation;
    let other = SessionRef::new(open.host_id.clone(), "session-other");

    let error = controller
        .dispatch_scoped(&other, generation, AppAction::Interrupt)
        .await
        .expect_err("a scoped action for another session must be rejected");
    assert_eq!(error.code, ErrorCode::NotOpen);

    let after = all(&controller).conversation;
    assert_eq!(after.session, Some(open));
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.command, before.command);
    assert_eq!(after.composer, before.composer);
}

#[tokio::test]
async fn scoped_dispatch_with_old_generation_after_reopen_is_rejected() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let initial = all(&controller).conversation;
    let open = initial
        .session
        .clone()
        .expect("scenario seeds an open conversation");
    let old_generation = initial.generation;
    let other = SessionRef::new(open.host_id.clone(), "session-other");

    controller
        .dispatch(AppAction::OpenConversation { session: other })
        .await
        .expect("open another session");
    controller
        .dispatch(AppAction::OpenConversation {
            session: open.clone(),
        })
        .await
        .expect("reopen the original session");

    let reopened = all(&controller).conversation;
    assert_eq!(reopened.session, Some(open.clone()));
    assert!(
        reopened.generation > old_generation,
        "reopening the same session must advance its open generation"
    );
    let before = reopened.clone();

    let error = controller
        .dispatch_scoped(&open, old_generation, AppAction::Interrupt)
        .await
        .expect_err("a stale generation for the reopened session must be rejected");
    assert_eq!(error.code, ErrorCode::NotOpen);
    let after = all(&controller).conversation;
    assert_eq!(after.revision, before.revision);
    assert_eq!(after.command, before.command);

    controller
        .dispatch_scoped(&open, reopened.generation, AppAction::Interrupt)
        .await
        .expect("the current generation reaches the reopened conversation");
    assert_eq!(
        all(&controller).conversation.command.status,
        crate::app_state::snapshot::AppCommandStatus::Settled
    );
}

#[tokio::test]
async fn forking_an_explicit_session_reports_the_child() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    controller
        .dispatch(AppAction::ForkSessionAt {
            session: SessionRef::new("host-local", "session-a"),
        })
        .await
        .expect("fork");
    wait_until(&controller, |controller| {
        all(controller).session_management.fork.status == MutationStatus::Confirmed
    })
    .await;
    let fork = all(&controller).session_management.fork;
    assert_eq!(fork.child_session_id.as_deref(), Some("session-a-fork"));
}

#[tokio::test]
async fn waiting_for_quiescence_publishes_the_terminal_phase() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::WaitForQuiescence { timeout_ms: 5_000 })
        .await
        .expect("wait");
    wait_until(&controller, |controller| {
        conversation(controller).wait.phase == WaitPhase::Quiescent
    })
    .await;
}

#[tokio::test]
async fn cancelling_an_already_finished_wait_keeps_the_terminal_phase() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::WaitForQuiescence { timeout_ms: 5_000 })
        .await
        .expect("wait");
    wait_until(&controller, |controller| {
        conversation(controller).wait.phase == WaitPhase::Quiescent
    })
    .await;
    controller
        .dispatch(AppAction::CancelWait)
        .await
        .expect("cancel");
    assert_eq!(conversation(&controller).wait.phase, WaitPhase::Quiescent);
}

#[tokio::test]
async fn cancelling_an_active_wait_reports_it() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::WaitForQuiescence { timeout_ms: 5_000 })
        .await
        .expect("wait");
    controller
        .dispatch(AppAction::CancelWait)
        .await
        .expect("cancel");
    let snapshot = conversation(&controller);
    assert!(matches!(
        snapshot.wait.phase,
        WaitPhase::Cancelled | WaitPhase::Quiescent
    ));
}

#[tokio::test]
async fn host_catalog_load_projects_the_host_catalog_without_an_active_conversation() {
    let (controller, backend) = scenario_controller("management.model-picker");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    let management = all(&controller).session_management;
    assert_eq!(
        management.session, None,
        "closing the open conversation must release the management session scope"
    );
    assert_eq!(management.host_id, "host-local");

    controller
        .dispatch(AppAction::LoadHostModelCatalog {
            host_id: "host-local".to_owned(),
            instance_id: None,
        })
        .await
        .expect("host catalog");
    let management = all(&controller).session_management;
    assert_eq!(
        backend.host_catalog_reads(),
        1,
        "a Host catalog load with no open conversation must reach the backend"
    );
    assert_eq!(management.host_id, "host-local");
    assert_eq!(management.session, None);
    assert_eq!(management.catalog_status, LoadStatus::Ready);
    assert_eq!(
        management
            .catalog
            .expect("host catalog projected")
            .providers[0]
            .id,
        "openai"
    );
}

#[tokio::test]
async fn closing_a_conversation_releases_the_management_scope_for_host_catalog() {
    let (controller, backend) = scenario_controller("management.model-picker");
    let session = SessionRef::new("host-local", "session-models");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    assert_eq!(
        all(&controller).session_management.session,
        Some(session.clone())
    );

    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    let closed = all(&controller);
    assert_eq!(closed.conversation.session, None);
    assert_eq!(
        closed.session_management.session, None,
        "CloseConversation must release the session-management scope"
    );
    assert_eq!(closed.session_management.host_id, "host-local");

    controller
        .dispatch(AppAction::LoadHostModelCatalog {
            host_id: "host-local".to_owned(),
            instance_id: None,
        })
        .await
        .expect("host catalog");
    assert_eq!(backend.host_catalog_reads(), 1);
    let management = all(&controller).session_management;
    assert_eq!(management.session, None);
    assert_eq!(management.host_id, "host-local");
    assert_eq!(management.catalog_status, LoadStatus::Ready);
    assert!(management.catalog.is_some());
}

#[tokio::test]
async fn active_conversation_keeps_its_session_catalog_scope() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await
        .expect("session model");
    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: session.clone(),
        })
        .await
        .expect("session catalog");
    let active = all(&controller).session_management;
    assert_eq!(active.session, Some(session.clone()));
    assert_eq!(active.catalog_status, LoadStatus::Ready);
    assert!(active.session_model.is_some());

    // A Host catalog load while a conversation is open must not replace the
    // active session projection with a Host-only one.
    controller
        .dispatch(AppAction::LoadHostModelCatalog {
            host_id: "host-local".to_owned(),
            instance_id: None,
        })
        .await
        .expect("host catalog");
    assert_eq!(backend.host_catalog_reads(), 0);
    let management = all(&controller).session_management;
    assert_eq!(management.session, Some(session));
    assert!(management.session_model.is_some());
}

#[test]
fn wait_phase_maps_input_required_kinds() {
    use crate::api::{InputKind, WaitObservation, WaitReason, WaitState};
    let observation = |kind: InputKind| {
        Ok(WaitObservation {
            session_id: "session".into(),
            reason: WaitReason::InputRequired,
            state: WaitState {
                active: true,
                running: true,
                queue_available: false,
                pending_input: vec![kind],
            },
        })
    };
    assert_eq!(
        wait_phase(observation(InputKind::Approval)),
        WaitPhase::ApprovalInput
    );
    assert_eq!(
        wait_phase(observation(InputKind::Question)),
        WaitPhase::QuestionInput
    );
    assert_eq!(
        wait_phase(Err(crate::api::CoreError::Timeout)),
        WaitPhase::TimedOut
    );
}

#[tokio::test]
async fn opening_a_conversation_streams_history_and_state() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-idle"),
        })
        .await
        .expect("open");
    wait_until(&controller, |controller| {
        conversation(controller).timeline.len() == 2
            && conversation(controller).status == LoadStatus::Ready
    })
    .await;
    let snapshot = conversation(&controller);
    assert_eq!(snapshot.approvals.len(), 1);
    assert_eq!(snapshot.questions.batches.len(), 1);
    assert!(snapshot.watch.live);
    assert!(!snapshot.composer.can_interrupt);
}

#[tokio::test]
async fn opening_a_known_running_session_does_not_offer_start_if_idle() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-running"),
        })
        .await
        .expect("open");

    // The source list already says this session is running. Until the live
    // observation delivers its first State update, the composer must not
    // advertise start-if-idle as an available delivery.
    let snapshot = conversation(&controller);
    assert!(snapshot.running);
    assert!(
        !snapshot.delivery.choices.contains(&AppDeliveryChoice::Send),
        "start-if-idle must not be offered for a known running session"
    );
    assert!(snapshot.composer.can_interrupt);
}

#[tokio::test]
async fn opening_a_filtered_out_session_still_uses_its_inventory_row() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    controller
        .dispatch(AppAction::SearchSessions {
            query: "no matching session".to_owned(),
        })
        .await
        .expect("filter");
    assert!(all(&controller).session_list.rows.is_empty());
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-running"),
        })
        .await
        .expect("open");

    // Search and archive filters change the visible switcher rows, not the
    // Host-scoped inventory. Opening by identity must still find the title and
    // run state that the hidden row already holds.
    let snapshot = conversation(&controller);
    assert!(snapshot.running);
    assert_eq!(
        shell(&controller).last_session.expect("last session").title,
        "Migrate the transcript"
    );
}

#[tokio::test]
async fn conversation_snapshot_projects_the_next_attention_session() {
    let mut scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    for session in &mut scenario.sessions {
        if session.session_id == "session-other" {
            session.needs_confirmation = true;
        }
    }
    let backend = Arc::new(ScenarioBackend::new(scenario.clone()));
    let controller = AppController::with_parts(
        backend,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session_a = SessionRef::new("host-local", "session-idle");
    let session_b = SessionRef::new("host-local", "session-other");
    let pending_b = Some(AttentionSessionTarget {
        session: session_b.clone(),
        title: "Investigate flake".to_owned(),
    });

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    wait_until(&controller, |controller| {
        let open = conversation(controller);
        !open.approvals.is_empty() && !open.questions.batches.is_empty()
    })
    .await;

    // The open session's own confirmation is excluded; the other pending
    // session of the same Host is named with its title.
    assert_eq!(
        conversation(&controller).next_attention_session,
        pending_b,
        "the next attention target must point at the other pending session"
    );

    // Resolving the open session's own approvals and questions leaves the
    // other session's confirmation untouched, so the target stays.
    controller
        .dispatch(AppAction::Approve {
            approval_id: "approval-1".to_owned(),
        })
        .await
        .expect("approve");
    controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "q1".to_owned(),
                selected: vec!["Yes".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect("answer");
    assert_eq!(conversation(&controller).next_attention_session, pending_b);

    // Switching to that session makes it the open one; with no other session
    // waiting on the user the projection clears.
    controller
        .dispatch(AppAction::OpenConversation { session: session_b })
        .await
        .expect("open b");
    assert_eq!(conversation(&controller).next_attention_session, None);
}

#[tokio::test]
async fn conversation_snapshot_has_no_next_attention_session_without_another_pending_session() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    assert_eq!(conversation(&controller).next_attention_session, None);

    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-idle"),
        })
        .await
        .expect("open");
    wait_until(&controller, |controller| {
        !conversation(controller).approvals.is_empty()
    })
    .await;

    // Only the open session itself needs confirmation; the other seeded
    // session is idle, so the projection stays absent.
    assert_eq!(conversation(&controller).next_attention_session, None);
}

#[tokio::test]
async fn sending_reconciles_the_optimistic_bubble() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::SendMessage {
            text: "Ship it".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("send");
    let snapshot = conversation(&controller);
    let last = snapshot.timeline.last().expect("item");
    assert_eq!(last.role, ItemRole::User);
    assert_eq!(last.state, ItemState::Committed);
    assert!(last.item_id.starts_with("committed-"));
    assert_eq!(
        snapshot.command.status,
        crate::app_state::snapshot::AppCommandStatus::Settled
    );
    assert!(matches!(
        controller.snapshot(StoreScope::Conversation),
        StoreSnapshot::Conversation(_)
    ));
}

#[tokio::test]
async fn empty_messages_and_unsupported_delivery_are_rejected() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    let error = controller
        .dispatch(AppAction::SendMessage {
            text: "   ".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect_err("empty");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let error = controller
        .dispatch(AppAction::SetDelivery {
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect_err("running source cannot start-if-idle");
    assert_eq!(error.code, ErrorCode::Unsupported);
    controller
        .dispatch(AppAction::SetDelivery {
            delivery: AppDeliveryChoice::Steer,
        })
        .await
        .expect("steering is supported");
    assert_eq!(
        conversation(&controller).delivery.selected,
        Some(AppDeliveryChoice::Steer)
    );
}

#[tokio::test]
async fn actions_without_an_open_conversation_fail_cleanly() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    let error = controller
        .dispatch(AppAction::SendMessage {
            text: "hello".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect_err("no conversation");
    assert_eq!(error.code, ErrorCode::NotOpen);
    let error = controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect_err("no conversation");
    assert_eq!(error.code, ErrorCode::NotOpen);
}

#[tokio::test]
async fn live_preview_pushes_text_deltas_and_commits_a_message() {
    let (controller, backend) = scenario_controller("conversation.running-tools");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-running"),
        })
        .await
        .expect("open");
    wait_until(&controller, |controller| {
        conversation(controller).status == LoadStatus::Ready
    })
    .await;
    let mut events = controller.subscribe_events();
    let key = crate::api::SessionKey {
        host_id: "host-local".to_owned(),
        session_id: "session-running".to_owned(),
    };
    assert!(backend.push_view_update(
        &key,
        ViewUpdate::Preview {
            attempt: scenario_attempt("attempt-1"),
            block_id: "block-1".to_owned(),
            kind: crate::conversation::BlockKind::Text,
            text: "Hello".to_owned(),
            replace: false,
            incomplete: false,
        }
    ));
    let mut saw_delta = false;
    for _ in 0..100 {
        match events.try_recv() {
            Ok(AppEvent::Delta(LiveDelta::TextDelta { chunk, .. })) => {
                assert_eq!(chunk, "Hello");
                saw_delta = true;
                break;
            }
            Ok(_) => {}
            Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
        }
    }
    assert!(saw_delta, "expected a text delta");
    wait_until(&controller, |controller| {
        !conversation(controller).preview.blocks.is_empty()
    })
    .await;
    let preview = conversation(&controller).preview;
    assert_eq!(preview.attempt_id.as_deref(), Some("attempt-1"));
    assert_eq!(preview.blocks[0].text, "Hello");
}

#[tokio::test]
async fn older_history_and_queue_actions_are_projected() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::LoadOlderHistory)
        .await
        .expect("older history");
    assert!(!conversation(&controller).history.loading);
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("queue");
    let snapshot = conversation(&controller);
    assert_eq!(snapshot.queue_status, LoadStatus::Ready);
    assert!(snapshot.queue.expect("queue").available);
    controller
        .dispatch(AppAction::QueueAction {
            item_id: "missing".to_owned(),
            action: QueueItemAction::Remove,
            text: None,
        })
        .await
        .expect("queue mutation");
}

#[tokio::test]
async fn an_answer_that_names_no_question_is_rejected_and_keeps_the_batch() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let error = controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "unknown".to_owned(),
                selected: vec!["Yes".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect_err("an answer for a question outside the batch must be rejected");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert_eq!(
        conversation(&controller).questions.batches.len(),
        1,
        "a rejected answer must leave the batch answerable"
    );
}

#[tokio::test]
async fn an_answer_with_a_label_the_batch_does_not_offer_is_rejected() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let error = controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "q1".to_owned(),
                selected: vec!["Nope".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect_err("a label the question does not offer must be rejected");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert_eq!(conversation(&controller).questions.batches.len(), 1);
}

#[tokio::test]
async fn approvals_resolve_and_questions_answer() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::Approve {
            approval_id: "approval-1".to_owned(),
        })
        .await
        .expect("approve");
    assert!(conversation(&controller).approvals.is_empty());
    controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "q1".to_owned(),
                selected: vec!["Yes".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect("answer");
    let error = controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "missing".to_owned(),
            answers: Vec::new(),
        })
        .await
        .expect_err("missing batch");
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = controller
        .dispatch(AppAction::Approve {
            approval_id: "missing".to_owned(),
        })
        .await
        .expect_err("missing approval");
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn a_rejected_queue_action_reports_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            queue_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    let error = controller
        .dispatch(AppAction::QueueAction {
            item_id: "item-1".to_owned(),
            action: QueueItemAction::Remove,
            text: None,
        })
        .await
        .expect_err("a rejected queue receipt must report failure");
    assert_eq!(error.code, ErrorCode::HostRejected);
}

#[tokio::test]
async fn a_rejected_interrupt_reports_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            interrupt_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    let error = controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect_err("a rejected interrupt must report failure");
    assert_eq!(error.code, ErrorCode::HostRejected);
}

#[tokio::test]
async fn model_selection_is_policy_checked_and_applied() {
    let (controller, _) = scenario_controller("management.model-picker");
    controller
        .dispatch(AppAction::LoadModelCatalog)
        .await
        .expect("catalog");
    let picker = all(&controller).session_management.picker.expect("picker");
    assert_eq!(picker.groups.len(), 1);
    assert_eq!(
        picker.effective.expect("badge").effort.as_deref(),
        Some("high")
    );
    controller
        .dispatch(AppAction::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("low".to_owned()),
        })
        .await
        .expect("select");
    let management = all(&controller).session_management;
    assert_eq!(management.selection.status, MutationStatus::Confirmed);
    assert_eq!(
        management.selection.default_persistence.as_deref(),
        Some("persisted")
    );

    let scenario =
        crate::app_state::scenario::scenario_by_id("management.model-picker").expect("scenario");
    let stale = AppController::with_parts(
        Arc::new(ScenarioBackend::new(scenario.clone())),
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        None,
    );
    stale
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-models"),
        })
        .await
        .expect("open");
    stale
        .dispatch(AppAction::LoadModelCatalog)
        .await
        .expect("catalog");
    let error = stale
        .dispatch(AppAction::SelectModel {
            provider: "other".to_owned(),
            model: "gpt-5".to_owned(),
            effort: None,
        })
        .await
        .expect_err("choice is not in the catalog");
    assert_eq!(error.code, ErrorCode::StaleCatalog);
    assert!(all(&stale).session_management.picker.expect("picker").stale);
    stale
        .dispatch(AppAction::ClearStaleCatalog)
        .await
        .expect("clear");
    assert!(!all(&stale).session_management.picker.expect("picker").stale);
}

#[tokio::test]
async fn a_rejected_model_selection_is_not_confirmed() {
    let controller = scenario_controller_with_behavior(
        "management.model-picker",
        crate::app_state::scenario::ScenarioBehavior {
            model_selection_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadModelCatalog)
        .await
        .expect("catalog");
    let error = controller
        .dispatch(AppAction::SelectModel {
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("low".to_owned()),
        })
        .await
        .expect_err("a rejected model selection must report failure");
    assert_eq!(error.code, ErrorCode::HostRejected);
    let selection = all(&controller).session_management.selection;
    assert_eq!(selection.status, MutationStatus::Failed);
    assert_eq!(
        selection.error.expect("selection error").code,
        ErrorCode::HostRejected
    );
}

#[tokio::test]
async fn create_and_fork_are_projected_with_confirmed_identities() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    controller
        .dispatch(AppAction::CreateSession {
            host_id: "host-local".to_owned(),
            request: crate::app_state::snapshot::SessionCreateRequest::default(),
        })
        .await
        .expect("create");
    let create: CreateSessionView = all(&controller).session_management.create;
    assert_eq!(create.status, MutationStatus::Confirmed);
    assert!(create
        .session_id
        .as_deref()
        .is_some_and(|id| id.starts_with("session-created-")));
    let created_id = create.session_id.expect("created identity");
    let list = all(&controller).session_list;
    let created_row = list
        .rows
        .iter()
        .find(|row| row.session_id == created_id)
        .expect("the created row is inserted without a list refresh");
    assert!(created_row.blank);
    assert_eq!(created_row.agent_name.as_deref(), Some("DSH"));

    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::ForkSession)
        .await
        .expect("fork");
    let fork = all(&controller).session_management.fork;
    assert_eq!(fork.status, MutationStatus::Confirmed);
    assert_eq!(fork.child_session_id.as_deref(), Some("session-idle-fork"));
    assert_eq!(fork.working_directory.as_deref(), Some("/work/whalerein"));
    assert_eq!(
        fork.child.expect("fork child details").session_id,
        "session-idle-fork"
    );
    let list = all(&controller).session_list;
    let child_row = list
        .rows
        .iter()
        .find(|row| row.session_id == "session-idle-fork")
        .expect("the fork child row is inserted from the receipt and parent");
    assert_eq!(child_row.agent_name.as_deref(), Some("DSH"));
}

#[tokio::test]
async fn session_management_reads_details_agents_and_catalogs() {
    let (controller, _) = scenario_controller("management.model-picker");
    let session = SessionRef::new("host-local", "session-models");
    controller
        .dispatch(AppAction::LoadSessionDetails {
            session: session.clone(),
        })
        .await
        .expect("details");
    let management = all(&controller).session_management;
    assert_eq!(management.details_status, LoadStatus::Ready);
    let details = management.details.expect("details");
    assert_eq!(details.session_id, "session-models");
    assert_eq!(details.host_id, "host-local");
    assert!(details.can_fork);
    assert!(details.capabilities.expect("capabilities").session_fork);

    controller
        .dispatch(AppAction::LoadSessionAgents {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("agents");
    let management = all(&controller).session_management;
    assert_eq!(management.agents_status, LoadStatus::Ready);
    assert_eq!(management.agents.len(), 1);
    assert_eq!(management.agents[0].agent_id, "agent-1");
    assert_eq!(management.agents[0].availability, "online");

    controller
        .dispatch(AppAction::LoadSessionCreateAgents {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("create agents");
    assert_eq!(all(&controller).session_management.agents.len(), 1);

    controller
        .dispatch(AppAction::LoadSessionCreateSupport {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("create support");
    let management = all(&controller).session_management;
    assert!(management.create_supported_known);
    assert!(management.create_supported);
    assert!(management.can_create);

    controller
        .dispatch(AppAction::SelectModelAt {
            session: session.clone(),
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("low".to_owned()),
        })
        .await
        .expect("select at session");
    let selection = all(&controller).session_management.selection;
    assert_eq!(selection.status, MutationStatus::Confirmed);
    assert_eq!(selection.effect_scope.as_deref(), Some("session"));
    assert!(selection.default_persistence_confirmed);
    assert!(selection.submitted);

    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: session.clone(),
        })
        .await
        .expect("session catalog");
    let management = all(&controller).session_management;
    assert_eq!(management.catalog_status, LoadStatus::Ready);
    assert_eq!(
        management.catalog.expect("catalog").providers[0].id,
        "openai"
    );

    controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await
        .expect("session model");
    let management = all(&controller).session_management;
    assert_eq!(management.session_model_status, LoadStatus::Ready);
    assert!(management.session_model.expect("model").pending_known);

    controller
        .dispatch(AppAction::LoadHostModelCatalog {
            host_id: "host-local".to_owned(),
            instance_id: None,
        })
        .await
        .expect("host catalog");
    assert_eq!(
        all(&controller)
            .session_management
            .catalog
            .expect("catalog")
            .providers
            .len(),
        1
    );
}

#[tokio::test]
async fn inspecting_another_session_leaves_the_active_management_projection_intact() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let active = SessionRef::new("host-local", "session-idle");
    let inspected = SessionRef::new("host-local", "session-other");
    let before = all(&controller).session_management;
    assert_eq!(before.session, Some(active.clone()));
    assert!(before.catalog.is_some());
    assert!(before.picker.is_some());
    assert!(before.session_model.is_some());

    controller
        .dispatch(AppAction::LoadSessionDetails {
            session: inspected.clone(),
        })
        .await
        .expect("inspect details");
    let management = all(&controller).session_management;
    assert_eq!(
        management.session,
        Some(active.clone()),
        "details inspection must not rebind the active session"
    );
    assert_eq!(management.catalog, before.catalog);
    assert_eq!(management.picker, before.picker);
    assert_eq!(management.session_model, before.session_model);
    let inspection = management.inspection.expect("inspection projection");
    assert_eq!(inspection.session, inspected);
    assert_eq!(inspection.details_status, LoadStatus::Ready);
    assert_eq!(
        inspection.details.expect("inspected details").session_id,
        "session-other"
    );

    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: inspected.clone(),
        })
        .await
        .expect("inspect catalog");
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: inspected.clone(),
        })
        .await
        .expect("inspect model");
    let management = all(&controller).session_management;
    assert_eq!(management.session, Some(active));
    assert_eq!(management.catalog, before.catalog);
    assert_eq!(management.picker, before.picker);
    assert_eq!(management.session_model, before.session_model);
    let inspection = management.inspection.expect("inspection projection");
    assert_eq!(inspection.session, inspected);
    assert_eq!(inspection.catalog_status, LoadStatus::Ready);
    assert_eq!(inspection.session_model_status, LoadStatus::Ready);
    assert!(inspection.catalog.is_some());
    assert!(inspection.picker.is_some());
    assert!(inspection.effective_model.is_some());
}

#[tokio::test]
async fn identity_reset_clears_the_inspection_projection() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let inspected = SessionRef::new("host-local", "session-other");
    controller
        .dispatch(AppAction::LoadSessionDetails {
            session: inspected.clone(),
        })
        .await
        .expect("inspect details");
    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: inspected.clone(),
        })
        .await
        .expect("inspect catalog");
    assert!(all(&controller).session_management.inspection.is_some());

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget device");
    let management = all(&controller).session_management;
    assert!(
        management.inspection.is_none(),
        "identity reset must drop the inspection projection"
    );
    assert!(management.details.is_none());
}

#[tokio::test]
async fn selecting_a_model_for_the_inspected_session_keeps_the_active_selection() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let active = SessionRef::new("host-local", "session-idle");
    let inspected = SessionRef::new("host-local", "session-other");
    let active_selection_before = all(&controller).session_management.selection;
    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: inspected.clone(),
        })
        .await
        .expect("inspect catalog");
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: inspected.clone(),
        })
        .await
        .expect("inspect model");
    controller
        .dispatch(AppAction::SelectModelAt {
            session: inspected.clone(),
            provider: "openai".to_owned(),
            model: "gpt-5".to_owned(),
            effort: Some("low".to_owned()),
        })
        .await
        .expect("select inspected model");

    let management = all(&controller).session_management;
    assert_eq!(management.session, Some(active));
    assert_eq!(management.selection, active_selection_before);
    let inspection = management.inspection.expect("inspection projection");
    assert_eq!(inspection.session, inspected);
    assert_eq!(inspection.selection.status, MutationStatus::Confirmed);
    assert_eq!(
        inspection.selection.effect_scope.as_deref(),
        Some("session")
    );
}

#[tokio::test]
async fn attachment_metadata_is_described_without_fetching_bytes() {
    let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "attachment_descriptors":[{"attachment_ref":"att-9","name":"diagram.png",
            "media_type":"image/png","size":12}]
        }"#;
    let controller = AppController::for_fixture(json).expect("fixture");
    let session = SessionRef::new("studio-mac", "s-001");
    controller
        .dispatch(AppAction::DescribeAttachment {
            session: session.clone(),
            attachment_ref: "att-9".to_owned(),
        })
        .await
        .expect("describe");
    let descriptor = all(&controller)
        .attachments
        .descriptors
        .into_iter()
        .next()
        .expect("descriptor");
    assert_eq!(descriptor.attachment_ref, "att-9");
    assert_eq!(descriptor.name, "diagram.png");
    assert_eq!(descriptor.size, 12);
    assert!(descriptor.available);
    assert!(descriptor.session == session);
    // A known descriptor is reused without another metadata read.
    controller
        .dispatch(AppAction::DescribeAttachment {
            session: session.clone(),
            attachment_ref: "att-9".to_owned(),
        })
        .await
        .expect("known descriptor");
    let error = controller
        .dispatch(AppAction::DescribeAttachment {
            session,
            attachment_ref: "missing".to_owned(),
        })
        .await
        .expect_err("unknown reference");
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn retained_operations_are_listed_and_recovered_in_place() {
    let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "retained_operations":[{"operation_id":"send-1","kind":"send",
            "host_id":"studio-mac","session_id":"s-001","status":"uncertain"}],
          "pending_operations":[
            {"operation_id":"cmd-1","kind":"control","host_id":"studio-mac"},
            {"operation_id":"pair-1","kind":"pairing","host_id":"studio-mac"}
          ]
        }"#;
    let controller = AppController::for_fixture(json).expect("fixture");
    controller
        .dispatch(AppAction::LoadRetainedOperations)
        .await
        .expect("operations");
    let view = shell(&controller);
    assert_eq!(view.retained_operations.len(), 1);
    assert_eq!(view.retained_operations[0].operation_id, "send-1");
    assert_eq!(view.retained_operations[0].status, "uncertain");
    assert_eq!(view.pending_operations.len(), 2);

    controller
        .dispatch(AppAction::RecoverPendingCommand {
            operation_id: "cmd-1".to_owned(),
        })
        .await
        .expect("recover control");
    let view = shell(&controller);
    let recovered = view
        .pending_operations
        .iter()
        .find(|operation| operation.operation_id == "cmd-1")
        .expect("recovered control");
    assert_eq!(recovered.status, "confirmed");
    assert!(recovered.receipt.is_some());

    controller
        .dispatch(AppAction::RecoverPendingCommand {
            operation_id: "pair-1".to_owned(),
        })
        .await
        .expect("recover pairing");
    assert_eq!(
        shell(&controller)
            .pending_operations
            .iter()
            .find(|operation| operation.operation_id == "pair-1")
            .expect("recovered pairing")
            .status,
        "confirmed"
    );
    let error = controller
        .dispatch(AppAction::RecoverPendingCommand {
            operation_id: "missing".to_owned(),
        })
        .await
        .expect_err("unknown operation");
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = controller
        .dispatch(AppAction::RecoverPendingCommand {
            operation_id: String::new(),
        })
        .await
        .expect_err("empty operation");
    assert_eq!(error.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn retained_send_recovery_projects_the_reply_and_exact_content() {
    let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "retained_operations":[{"operation_id":"send-1","kind":"send",
            "host_id":"studio-mac","session_id":"s-001","status":"uncertain"}]
        }"#;
    let controller = AppController::for_fixture(json).expect("fixture");
    let session = SessionRef::new("studio-mac", "s-001");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::LoadRetainedOperations)
        .await
        .expect("operations");
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id: "send-1".to_owned(),
            follow: true,
        })
        .await
        .expect("recover retained send");

    let view = shell(&controller)
        .retained_operations
        .into_iter()
        .find(|operation| operation.operation_id == "send-1")
        .expect("retained send");
    assert_eq!(view.status, "confirmed");
    assert!(view.receipt.is_some());
    assert!(matches!(
        view.reply,
        Some(crate::app_state::snapshot::AppSendReply::Committed { .. })
    ));
    assert!(view.content.is_some());
    assert!(view.read_error.is_none());
    // The open conversation receives the recovered canonical reply.
    assert!(all(&controller)
        .conversation
        .timeline
        .iter()
        .any(|item| item.item_id.contains("send-1")));

    // A status-only recovery keeps the shell entry without content.
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id: "send-1".to_owned(),
            follow: false,
        })
        .await
        .expect("status-only recovery");
    let view = shell(&controller)
        .retained_operations
        .into_iter()
        .find(|operation| operation.operation_id == "send-1")
        .expect("retained send");
    assert!(view.content.is_none());
    assert!(view.reply.is_none());

    let error = controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id: "missing".to_owned(),
            follow: true,
        })
        .await
        .expect_err("unknown send");
    assert_eq!(error.code, ErrorCode::NotFound);
    let error = controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id: String::new(),
            follow: true,
        })
        .await
        .expect_err("empty send");
    assert_eq!(error.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn exact_message_read_projects_content_and_rejects_a_malformed_reference() {
    let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}]
        }"#;
    let controller = AppController::for_fixture(json).expect("fixture");
    let session = SessionRef::new("studio-mac", "s-001");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let reference = AppMessageReference {
        session: session.clone(),
        message_id: "message-7".to_owned(),
        source_locator: "locator-1".to_owned(),
        projection_id: "projection-1".to_owned(),
    };
    controller
        .dispatch(AppAction::ReadHistoryMessage {
            reference: reference.clone(),
        })
        .await
        .expect("exact read");
    let read = shell(&controller).last_read_message.expect("read result");
    assert_eq!(read.reference.message_id, "message-7");
    assert!(read.error.is_none());
    assert!(read.message.is_some());
    assert!(all(&controller)
        .conversation
        .timeline
        .iter()
        .any(|item| item.item_id == "message-7"));

    let error = controller
        .dispatch(AppAction::ReadHistoryMessage {
            reference: AppMessageReference {
                message_id: String::new(),
                ..reference
            },
        })
        .await
        .expect_err("malformed reference");
    assert_eq!(error.code, ErrorCode::InvalidInput);
}

#[tokio::test]
async fn cached_message_count_projects_cold_launch_evidence() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            cached_history: true,
            ..Default::default()
        },
    );
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::LoadCachedMessageCount {
            session: session.clone(),
        })
        .await
        .expect("cache evidence");
    let evidence = shell(&controller).cached_message.expect("evidence");
    assert_eq!(evidence.session, session);
    assert!(evidence.count > 0);
}

#[tokio::test]
async fn attachments_download_and_export_outcomes_are_recorded() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: SessionRef::new("host-local", "session-idle"),
            attachment_ref: "attachment-1".to_owned(),
            destination: "/tmp".to_owned(),
            file_name: Some("image.png".to_owned()),
            overwrite: false,
            media_type: "image/png".to_owned(),
            name: "image.png".to_owned(),
        })
        .await
        .expect("download");
    wait_until(&controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .first()
            .is_some_and(|transfer| transfer.state == TransferState::Completed)
    })
    .await;
    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .next()
        .expect("transfer");
    assert!(transfer.verified);
    // The download joins the destination with the OS separator.
    let expected = std::path::Path::new("/tmp")
        .join("image.png")
        .to_string_lossy()
        .into_owned();
    assert_eq!(transfer.local_path.as_deref(), Some(expected.as_str()));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::RecordAttachmentExport {
            session: session.clone(),
            attachment_ref: "attachment-1".to_owned(),
            outcome: AppExportOutcome::Exported,
            generation: transfer.generation,
        })
        .await
        .expect("export");
    assert_eq!(
        all(&controller)
            .attachments
            .transfers
            .first()
            .and_then(|transfer| transfer.export),
        Some(AppExportOutcome::Exported)
    );
    controller
        .dispatch(AppAction::CancelAttachment {
            session,
            attachment_ref: "attachment-1".to_owned(),
        })
        .await
        .expect("cancel");
}

#[tokio::test]
async fn diagnostics_capture_and_export_are_projected() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::RefreshDiagnostics)
        .await
        .expect("capture");
    let snapshot = all(&controller).diagnostics;
    assert_eq!(snapshot.capture_id.as_deref(), Some("scenario-capture"));
    assert_eq!(snapshot.host_labels, vec!["host-1".to_owned()]);
    controller
        .dispatch(AppAction::ExportDiagnostics {
            path: "/tmp/report.json".to_owned(),
        })
        .await
        .expect("export");
    let snapshot = all(&controller).diagnostics;
    assert_eq!(snapshot.export_path.as_deref(), Some("/tmp/report.json"));
    assert_eq!(snapshot.exported_bytes, Some(15));
}

#[tokio::test]
async fn closing_the_conversation_clears_the_scope() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    assert!(conversation(&controller).session.is_some());
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    let snapshot = conversation(&controller);
    assert!(snapshot.session.is_none());
    assert_eq!(snapshot.status, LoadStatus::Idle);
    assert!(snapshot.timeline.is_empty());
}

#[tokio::test]
async fn shell_hosts_sessions_and_search_are_dispatchable() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");
    assert_eq!(
        shell(&controller).auth,
        crate::app_state::snapshot::AuthState::Paired
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("sessions");
    assert_eq!(all(&controller).session_list.rows.len(), 3);
    controller
        .dispatch(AppAction::SearchSessions {
            query: "alpha".to_owned(),
        })
        .await
        .expect("search");
    assert_eq!(all(&controller).session_list.rows.len(), 2);
    controller
        .dispatch(AppAction::SearchSessions {
            query: String::new(),
        })
        .await
        .expect("clear search");
    controller
        .dispatch(AppAction::SetShowsArchived {
            shows_archived: true,
        })
        .await
        .expect("archived");
    let rows = all(&controller).session_list.rows;
    assert_eq!(rows.len(), 4);
    assert_eq!(rows.iter().filter(|row| row.archived).count(), 1);
    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-local".to_owned()),
        })
        .await
        .expect("active host");
    assert_eq!(
        shell(&controller).active_host.as_deref(),
        Some("host-local")
    );
    controller
        .dispatch(AppAction::DisconnectHost {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("disconnect");
    assert!(shell(&controller).active_host.is_none());
}

#[tokio::test]
async fn a_snapshot_required_load_more_reloads_page_one() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(crate::api::SessionList {
        sessions: vec![crate::api::SessionSummary {
            session_id: "session-1".into(),
            title: "One".into(),
            cwd: "/work".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: String::new(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent".into(),
            needs_confirmation: false,
        }],
        source: "remote".into(),
        complete: false,
        next_cursor: Some("cursor-1".into()),
        archived_count: 0,
        workspaces: Vec::new(),
    });
    backend.session_page_snapshot_required = true;
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("page one");
    assert!(all(&controller).session_list.has_more);

    controller
        .dispatch(AppAction::LoadMoreSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("stale cursor is reloaded transparently");
    let snapshot = all(&controller).session_list;
    assert!(snapshot.error.is_none());
    assert!(!snapshot.loading_more);
    assert_eq!(snapshot.rows.len(), 1);
    assert_eq!(snapshot.rows[0].session_id, "session-1");
    assert_eq!(
        calls
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        3,
        "the transparent reload must request page one again after the stale cursor"
    );
    assert_eq!(
        calls
            .session_page_cursors
            .lock()
            .expect("session page cursors")
            .as_slice(),
        [None, Some("cursor-1".to_owned()), None],
        "load-more must try the cursor, then reload page one without the stale cursor"
    );
}

#[tokio::test]
async fn a_stale_snapshot_required_load_more_cannot_reset_the_current_host() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.sessions_entered = Some(Arc::clone(&entered));
    backend.sessions_release = Some(Arc::clone(&release));
    backend.session_page_hold_cursor = Some("cursor-a".into());
    backend.session_page_snapshot_required = true;
    backend.sessions = Some(crate::api::SessionList {
        sessions: vec![crate::api::SessionSummary {
            session_id: "session-1".into(),
            title: "One".into(),
            cwd: "/work".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: String::new(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent".into(),
            needs_confirmation: false,
        }],
        source: "remote".into(),
        complete: false,
        next_cursor: Some("cursor-a".into()),
        archived_count: 0,
        workspaces: Vec::new(),
    });
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-a".into(),
        })
        .await
        .expect("host-a page one");
    assert!(all(&controller).session_list.has_more);

    // Hold the old Host's load-more request in flight while the user switches
    // to host-b and loads its page one.
    let stale_more = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadMoreSessions {
                    host_id: "host-a".into(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-b".into(),
        })
        .await
        .expect("host-b page one");
    assert_eq!(all(&controller).session_list.host_id, "host-b");

    release.notify_one();
    stale_more
        .await
        .expect("stale load-more task")
        .expect("stale load-more result");

    let snapshot = all(&controller).session_list;
    assert_eq!(
        snapshot.host_id, "host-b",
        "a stale snapshot-required error reset the list back to the previous Host"
    );
    assert!(snapshot.error.is_none());
    assert_eq!(snapshot.rows.len(), 1);
}

#[tokio::test]
async fn a_stale_open_does_not_replace_a_newer_reconnect_observation() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cached_history_entered = Some(Arc::clone(&entered));
    backend.cached_history_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    let session = SessionRef::new("host", "session");
    let open = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::OpenConversation { session })
                .await
        })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::ReconnectConversation)
        .await
        .expect("reconnect");
    release.notify_one();
    open.await.expect("open task").expect("open result");

    assert_eq!(
        calls
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the stale open must not replace the newer reconnect observation"
    );
}

#[tokio::test]
async fn a_session_filter_for_another_host_cannot_switch_the_list_back() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(crate::api::SessionList {
        sessions: Vec::new(),
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    });
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-a".into(),
        })
        .await
        .expect("load a");
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-b".into(),
        })
        .await
        .expect("load b");
    assert_eq!(all(&controller).session_list.host_id, "host-b");

    controller
        .dispatch(AppAction::SetSessionAgentFilter {
            host_id: "host-a".into(),
            agent_id: Some("agent".into()),
        })
        .await
        .expect("stale agent filter");
    let after_agent = all(&controller).session_list;
    assert_eq!(after_agent.host_id, "host-b");
    assert_eq!(after_agent.agent_filter, None);

    controller
        .dispatch(AppAction::SetSessionWorkspaceFilter {
            host_id: "host-a".into(),
            cwd: Some("/work".into()),
        })
        .await
        .expect("stale workspace filter");
    let after_workspace = all(&controller).session_list;
    assert_eq!(after_workspace.host_id, "host-b");
    assert_eq!(after_workspace.cwd_filter, None);
}

#[tokio::test]
async fn disconnecting_an_inactive_host_keeps_the_active_host() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let host = |id: &str| crate::api::HostInfo {
        host_id: id.into(),
        display_name: format!("Host {id}"),
        online: true,
        ..crate::api::HostInfo::default()
    };
    controller.update_state(|state| {
        state.shell.apply(crate::app_state::backend::ShellStatus {
            paired: true,
            hosts: vec![host("host-a"), host("host-b")],
            ..crate::app_state::backend::ShellStatus::default()
        });
    });
    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-b".to_owned()),
        })
        .await
        .expect("active host");
    controller
        .dispatch(AppAction::DisconnectHost {
            host_id: "host-a".to_owned(),
        })
        .await
        .expect("disconnect inactive");
    assert_eq!(shell(&controller).active_host.as_deref(), Some("host-b"));
    controller
        .dispatch(AppAction::DisconnectHost {
            host_id: "host-b".to_owned(),
        })
        .await
        .expect("disconnect active");
    assert!(shell(&controller).active_host.is_none());
}

#[tokio::test]
async fn drafts_round_trip_through_the_shared_controller() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "unsent text".to_owned(),
        })
        .await
        .expect("save draft");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("unsent text")
    );
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        Some("unsent text".to_owned())
    );

    controller
        .dispatch(AppAction::LoadDraft {
            session: session.clone(),
        })
        .await
        .expect("load draft");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("unsent text")
    );

    controller
        .dispatch(AppAction::ClearDraft {
            session: session.clone(),
        })
        .await
        .expect("clear draft");
    assert!(conversation(&controller).draft.is_none());
    assert_eq!(controller.read_draft(&session).await.expect("read"), None);
}

#[tokio::test]
async fn send_message_clears_persisted_draft_immediately() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "hello world".to_owned(),
        })
        .await
        .expect("save draft");
    controller
        .dispatch(AppAction::SendMessage {
            text: "hello world".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect("send");
    assert!(conversation(&controller).draft.is_none());
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        None,
        "persisted draft must be cleared on send so reopening does not resurrect sent text"
    );
}

#[tokio::test]
async fn queued_send_refreshes_pending_queue_and_exposes_running_state() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    assert!(conversation(&controller).running);
    controller
        .dispatch(AppAction::SendMessage {
            text: "follow up while running".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("queued send");
    let snap = conversation(&controller);
    assert!(snap.running);
    assert!(
        snap.queue.is_some(),
        "sending with Queue delivery must automatically refresh conversation.queue"
    );
}

#[tokio::test]
async fn host_monitor_projects_connection_rows_and_stops() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    assert!(shell(&controller).hosts[0].connection_state.is_none());
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-local".to_owned()],
        })
        .await
        .expect("monitor");
    wait_until(&controller, |controller| {
        shell(controller).hosts[0].connection_state.as_deref() == Some("connected")
    })
    .await;
    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

#[tokio::test]
async fn host_monitor_reconnect_auto_reconciles_failed_session_list() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller.shared.update(|state| {
        state.session_list.clear_hosts(&["host-local".to_owned()]);
        let token = state.session_list.begin_load("host-local");
        state
            .session_list
            .fail(token, AppError::new(ErrorCode::Timeout));
    });
    assert_eq!(
        all(&controller).session_list.display_state,
        crate::app_state::snapshot::SessionListDisplayState::Failed
    );

    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-local".to_owned()],
        })
        .await
        .expect("monitor");

    wait_until(&controller, |controller| {
        let list = all(controller).session_list;
        list.display_state == crate::app_state::snapshot::SessionListDisplayState::Content
            && list.error.is_none()
            && !list.rows.is_empty()
    })
    .await;

    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

#[tokio::test]
async fn host_monitor_reconnect_auto_recovers_failed_conversation() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-1");
    controller.shared.stop_observation();
    controller.shared.update(|state| {
        state.conversation.open(&session);
        state
            .conversation
            .open_failed(AppError::new(ErrorCode::HostOffline));
    });
    assert_eq!(
        all(&controller).conversation.status,
        crate::app_state::snapshot::LoadStatus::Failed
    );

    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-local".to_owned()],
        })
        .await
        .expect("monitor");

    wait_until(&controller, |controller| {
        all(controller).conversation.availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;

    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

fn single_session_list() -> crate::api::SessionList {
    crate::api::SessionList {
        sessions: vec![crate::api::SessionSummary {
            session_id: "session-1".into(),
            title: "Session one".into(),
            cwd: "/work".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: false,
            parent_session_id: String::new(),
            origin: String::new(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent".into(),
            needs_confirmation: false,
        }],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    }
}

/// Leave the active Host's list failed with no rows, so a later reconcile is
/// observable as a transition back to content.
fn fail_session_list_for_catalog(controller: &AppController, host_id: &str) {
    controller.shared.update(|state| {
        state.session_list.clear_hosts(&[host_id.to_owned()]);
        let token = state.session_list.begin_load(host_id);
        state
            .session_list
            .fail(token, AppError::new(ErrorCode::Timeout));
    });
}

fn session_list_is_content_with_rows(controller: &AppController) -> bool {
    let list = all(controller).session_list;
    list.display_state == crate::app_state::snapshot::SessionListDisplayState::Content
        && list.error.is_none()
        && !list.rows.is_empty()
}

fn session_list_is_failed(controller: &AppController) -> bool {
    all(controller).session_list.display_state
        == crate::app_state::snapshot::SessionListDisplayState::Failed
}

#[tokio::test]
async fn catalog_invalidation_reconciles_only_when_the_version_advances() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(single_session_list());
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    fail_session_list_for_catalog(&controller, "host");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host".into()],
        })
        .await
        .expect("monitor");

    calls.push_catalog_change("host", 5);
    wait_until(&controller, session_list_is_content_with_rows).await;

    // A repeated or regressed version is not an advance: the Host contract
    // asks clients to reconcile only when `version` advances, so the list
    // must stay untouched (and no page request may be issued).
    fail_session_list_for_catalog(&controller, "host");
    let pages = calls
        .session_page_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    calls.push_catalog_change("host", 5);
    calls.push_catalog_change("host", 4);
    // The advancing version is queued after the repeated/regressed hints. The
    // monitor drains its catalog channel in order, so completion of version 6
    // proves 5/4 did not schedule an extra reconcile (no fixed sleep needed).
    calls.push_catalog_change("host", 6);
    wait_until(&controller, session_list_is_content_with_rows).await;
    assert_eq!(
        calls
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        pages + 1,
        "only the advancing catalog version may reload the list"
    );
    assert!(!session_list_is_failed(&controller));

    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

#[tokio::test]
async fn restarting_the_host_monitor_does_not_strand_an_in_flight_session_list_reconcile() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(single_session_list());
    backend.sessions_entered = Some(Arc::clone(&entered));
    backend.sessions_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    fail_session_list_for_catalog(&controller, "host");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host".into()],
        })
        .await
        .expect("monitor");
    calls.push_catalog_change("host", 1);
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("catalog reconcile did not issue its page request");
    assert_eq!(
        all(&controller).session_list.display_state,
        crate::app_state::snapshot::SessionListDisplayState::Loading
    );

    // Shells restart the probe on foreground resume and network-path changes
    // while a catalog-triggered reconcile may already be loading its page.
    // That restart owns the connection probe, not the independent list load;
    // aborting the load would strand the store in `Loading`.
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host".into()],
        })
        .await
        .expect("restart monitor");
    release.notify_one();

    wait_until(&controller, session_list_is_content_with_rows).await;
    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

#[tokio::test]
async fn stopping_the_host_monitor_does_not_strand_an_in_flight_session_list_reconcile() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(single_session_list());
    backend.sessions_entered = Some(Arc::clone(&entered));
    backend.sessions_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    fail_session_list_for_catalog(&controller, "host");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host".into()],
        })
        .await
        .expect("monitor");
    calls.push_catalog_change("host", 1);
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("catalog reconcile did not issue its page request");
    assert_eq!(
        all(&controller).session_list.display_state,
        crate::app_state::snapshot::SessionListDisplayState::Loading
    );

    // Stopping the connection monitor must not abort the already-started
    // single-flight list reconcile: that would strand the store in Loading.
    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
    release.notify_one();
    wait_until(&controller, session_list_is_content_with_rows).await;
    assert!(session_list_is_content_with_rows(&controller));
}

#[tokio::test]
async fn host_monitor_reconnect_transition_reconciles_an_otherwise_healthy_list() {
    // The existing "reconnect" tests only observe the monitor's first
    // snapshot; this one drives an actual Reconnecting -> Connected transition
    // and proves it, not a degraded list state, schedules the reconcile.
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    backend.sessions = Some(single_session_list());
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host".into(),
        })
        .await
        .expect("page one");
    assert!(session_list_is_content_with_rows(&controller));
    let pages = calls
        .session_page_calls
        .load(std::sync::atomic::Ordering::SeqCst);

    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host".into()],
        })
        .await
        .expect("monitor");
    calls.push_connection_state("host", crate::api::ConnectionState::Reconnecting);
    wait_until(&controller, |controller| {
        shell(controller).hosts[0].connection_state.as_deref() == Some("reconnecting")
    })
    .await;
    calls.push_connection_state("host", crate::api::ConnectionState::Connected);
    wait_until(&controller, |controller| {
        shell(controller).hosts[0].connection_state.as_deref() == Some("connected")
            && calls
                .session_page_calls
                .load(std::sync::atomic::Ordering::SeqCst)
                > pages
    })
    .await;
    assert!(session_list_is_content_with_rows(&controller));

    controller
        .dispatch(AppAction::StopHostMonitor)
        .await
        .expect("stop monitor");
}

#[tokio::test]
async fn device_lifecycle_and_default_host_are_applied() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::SelectDefaultHost {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("default host");
    let snapshot = shell(&controller);
    assert_eq!(snapshot.default_host.as_deref(), Some("host-local"));
    assert_eq!(snapshot.active_host.as_deref(), Some("host-local"));
    assert_eq!(snapshot.service, "whalerein_cloud");

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    let snapshot = shell(&controller);
    assert_eq!(
        snapshot.auth,
        crate::app_state::snapshot::AuthState::SignedOut
    );
    assert!(snapshot.hosts.is_empty());
    assert!(snapshot.default_host.is_none());

    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::RevokeCloudHost {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("revoke host");
    let snapshot = shell(&controller);
    assert!(snapshot.hosts.is_empty());
    assert_eq!(snapshot.last_revocation_state.as_deref(), Some("revoked"));

    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::ForgetLocalDevice)
        .await
        .expect("forget local");
    assert!(shell(&controller).hosts.is_empty());
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::RevokeDevice)
        .await
        .expect("revoke device");
    assert!(shell(&controller).hosts.is_empty());
}

#[tokio::test]
async fn revoking_a_cloud_host_clears_its_session_and_conversation_projections() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let before = all(&controller);
    assert_eq!(before.session_list.host_id, "host-local");
    assert!(!before.session_list.rows.is_empty());
    assert!(before.conversation.session.is_some());

    controller
        .dispatch(AppAction::RevokeCloudHost {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("revoke host");

    let after = all(&controller);
    assert!(after.shell.hosts.is_empty());
    assert!(
        after.session_list.rows.is_empty(),
        "a revoked Host must not leave its sessions visible"
    );
    assert!(after.session_list.host_id.is_empty());
    assert!(
        after.conversation.session.is_none(),
        "a revoked Host must not leave its conversation open"
    );
}

#[tokio::test]
async fn a_stale_shell_refresh_cannot_resurrect_a_forgotten_identity() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        hosts: vec![crate::api::HostInfo {
            host_id: "host-old".into(),
            display_name: "Old Host".into(),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    });
    let controller = AppController::new(Arc::new(backend));
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let snapshot = shell(&controller);
    assert_eq!(
        snapshot.auth,
        crate::app_state::snapshot::AuthState::SignedOut
    );
    assert!(snapshot.hosts.is_empty());
    assert!(!snapshot.loading);
}

#[tokio::test]
async fn a_late_shell_refresh_cannot_restore_a_previous_cloud_account() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let shell_status = |account: &crate::app_state::snapshot::CloudAccountProfile| {
        crate::app_state::backend::ShellStatus {
            signed_in: true,
            service: "whalerein_cloud".into(),
            cloud: crate::app_state::snapshot::CloudSnapshot {
                account: Some(account.clone()),
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_first = Some(shell_status(&account_a));
    backend.shell_after = Some(shell_status(&account_b));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account b").account_id,
        "account-b",
        "a late shell refresh must not restore the previous Cloud account"
    );
}

#[tokio::test]
async fn a_shell_refresh_does_not_apply_a_superseded_account_after_an_aba_switch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let shell_status = |account: &crate::app_state::snapshot::CloudAccountProfile| {
        crate::app_state::backend::ShellStatus {
            signed_in: true,
            service: "whalerein_cloud".into(),
            cloud: crate::app_state::snapshot::CloudSnapshot {
                account: Some(account.clone()),
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_first = Some(shell_status(&account_b));
    backend.shell_after = Some(shell_status(&account_a));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a2&state=d".into(),
        })
        .await
        .expect("sign in account a again");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account a").account_id,
        account_a.account_id,
        "a shell refresh must not apply a status captured for the intermediate account"
    );
}

#[tokio::test]
async fn a_shell_refresh_does_not_apply_a_stale_same_account_status_after_an_aba_switch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let shell_status = |host_id: &str| crate::app_state::backend::ShellStatus {
        signed_in: true,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account_a.clone()),
            ..Default::default()
        },
        hosts: vec![crate::api::HostInfo {
            host_id: host_id.into(),
            display_name: host_id.into(),
            online: true,
            ..Default::default()
        }],
        ..Default::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_first = Some(shell_status("host-old"));
    backend.shell_after = Some(shell_status("host-new"));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a2&state=d".into(),
        })
        .await
        .expect("sign in account a again");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let hosts = shell(&controller).hosts;
    assert!(
        hosts.iter().any(|host| host.host_id == "host-new"),
        "the refreshed shell must show the status loaded after the ABA switch"
    );
    assert!(
        !hosts.iter().any(|host| host.host_id == "host-old"),
        "a shell status captured before the ABA switch must not overwrite current hosts"
    );
}

fn shell_cloud_status(
    account: Option<&crate::app_state::snapshot::CloudAccountProfile>,
    signed_in: bool,
) -> crate::app_state::backend::ShellStatus {
    crate::app_state::backend::ShellStatus {
        signed_in,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: account.cloned(),
            ..Default::default()
        },
        ..Default::default()
    }
}

#[tokio::test]
async fn shell_load_drops_a_stale_status_after_an_account_switch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    // The first two loads still return the status captured under A. The third
    // is a correct B status, so the old unbounded retry stops on one extra
    // call instead of running forever.
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        shell_cloud_status(Some(&account_a), true),
        shell_cloud_status(Some(&account_a), true),
        shell_cloud_status(Some(&account_b), true),
    ])));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    release.notify_one();
    let result = refresh.await.expect("refresh task");

    assert_eq!(
        backend
            .shell_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "a moved account fence allows one retry and then stops"
    );
    result.expect("refresh result");
    let snapshot = shell(&controller);
    assert_eq!(
        snapshot.cloud.account.expect("account b").account_id,
        "account-b",
        "a load captured under A must not be applied after the switch to B"
    );
    assert!(
        !snapshot.loading,
        "an exhausted refresh must settle loading"
    );
}

#[tokio::test]
async fn shell_load_started_signed_out_does_not_adopt_a_signed_in_status() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        shell_cloud_status(Some(&account_a), true),
        shell_cloud_status(Some(&account_a), true),
    ])));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    // No session yet: the load starts with no Cloud account.
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;

    // The shell signs in to B and then signs out while the stale load is
    // pending; both transitions move the account fence.
    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out account b");
    release.notify_one();
    let result = refresh.await.expect("refresh task");

    let snapshot = shell(&controller);
    assert!(
        snapshot.cloud.account.is_none(),
        "a signed-in status captured when the load started signed out must not resurrect an account"
    );
    assert_eq!(
        backend
            .shell_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the stale signed-in status is retried once and then dropped"
    );
    result.expect("refresh result");
    assert!(
        !snapshot.loading,
        "an exhausted refresh must settle loading"
    );
}

#[tokio::test]
async fn shell_load_keeps_a_same_account_signed_out_status() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    // The backend ended the Cloud session but still reports the account it was
    // signed in to. That is a legitimate sign-out, not an account switch.
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        shell_cloud_status(Some(&account), false),
    ])));
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let snapshot = shell(&controller);
    assert_eq!(
        snapshot.auth,
        crate::app_state::snapshot::AuthState::SignedOut,
        "a signed-out status for the same account must still apply"
    );
    assert_eq!(
        snapshot.cloud.account.expect("retained account").account_id,
        account.account_id
    );
    assert_eq!(
        backend
            .shell_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the same-account signed-out status applies on the first load"
    );
}

#[tokio::test]
async fn refresh_shell_adopts_the_locally_retained_cloud_account() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let status = crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        service: "whalerein_cloud".into(),
        hosts: vec![crate::api::HostInfo {
            host_id: "host-a".into(),
            display_name: "Host A".into(),
            online: true,
            ..Default::default()
        }],
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account.clone()),
            current_session_id: Some("session-a".into()),
            ..Default::default()
        },
        ..Default::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(status.clone());
    backend.shell_after = Some(status);
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");

    let snapshot = shell(&controller);
    assert_eq!(
        snapshot
            .cloud
            .account
            .expect("retained cloud account")
            .account_id,
        account.account_id,
        "the first shell load must adopt a locally retained signed-in account"
    );
    assert_eq!(
        snapshot
            .hosts
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-a"]
    );
    assert_eq!(
        calls.shell_calls.load(std::sync::atomic::Ordering::SeqCst),
        1,
        "an initial account discovery is not a stale account switch"
    );
}

#[tokio::test]
async fn shell_load_drops_a_signed_out_status_captured_under_another_account() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_entered = Some(Arc::clone(&entered));
    backend.shell_release = Some(Arc::clone(&release));
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        shell_cloud_status(None, false),
        shell_cloud_status(Some(&account), true),
    ])));
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshShell).await })
    };
    entered.notified().await;
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let snapshot = shell(&controller);
    assert_eq!(
        snapshot.cloud.account.expect("account a").account_id,
        account.account_id,
        "a signed-out capture must not erase the signed-in account"
    );
    assert_eq!(
        backend
            .shell_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the signed-out capture is retried once for the signed-in account"
    );
    assert!(
        !snapshot.loading,
        "an exhausted refresh must settle loading"
    );
}

#[tokio::test]
async fn a_late_cloud_account_refresh_cannot_apply_an_intermediate_account_after_an_aba_switch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let mut backend = BarrierBackend::new();
    backend.cloud_refresh_entered = Some(Arc::clone(&entered));
    backend.cloud_refresh_release = Some(Arc::clone(&release));
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshCloudAccount).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a2&state=d".into(),
        })
        .await
        .expect("sign in account a again");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account a").account_id,
        account_a.account_id,
        "a late account refresh must not install the intermediate account"
    );
}

#[tokio::test]
async fn a_late_session_load_cannot_resurrect_a_forgotten_identity() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.sessions_entered = Some(Arc::clone(&entered));
    backend.sessions_release = Some(Arc::clone(&release));
    backend.sessions = Some(crate::api::SessionList {
        sessions: vec![crate::api::SessionSummary {
            session_id: "session-old".into(),
            title: "Old session".into(),
            cwd: "/old".into(),
            created_at_unix_ms: 1,
            updated_at_unix_ms: 2,
            running: false,
            agent_available: true,
            blank: true,
            parent_session_id: String::new(),
            origin: "local".into(),
            history_cursor: String::new(),
            source_capabilities: None,
            queued_prompts: 0,
            archived: false,
            instance_id: "agent".into(),
            needs_confirmation: false,
        }],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    });
    let controller = AppController::new(Arc::new(backend));
    let load = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessions {
                    host_id: "host-old".into(),
                })
                .await
        })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    release.notify_one();
    load.await.expect("load task").expect("load result");

    let list = all(&controller).session_list;
    assert!(
        list.rows.is_empty(),
        "a late load must not restore sessions from the forgotten identity"
    );
}

#[tokio::test]
async fn forgetting_a_device_clears_session_management_projections() {
    let (controller, _) = scenario_controller("management.model-picker");
    controller
        .dispatch(AppAction::LoadSessionAgents {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("agents");
    assert_eq!(all(&controller).session_management.agents.len(), 1);

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");

    let management = all(&controller).session_management;
    assert!(
        management.agents.is_empty(),
        "forgetting the device must drop the previous identity's Agent rows"
    );
}

#[tokio::test]
async fn forgetting_a_device_clears_attachment_projections() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: SessionRef::new("host-local", "session-idle"),
            attachment_ref: "attachment-1".to_owned(),
            destination: "/tmp".to_owned(),
            file_name: Some("image.png".to_owned()),
            overwrite: false,
            media_type: "image/png".to_owned(),
            name: "image.png".to_owned(),
        })
        .await
        .expect("download");
    wait_until(&controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .first()
            .is_some_and(|transfer| transfer.state == TransferState::Completed)
    })
    .await;

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");

    let attachments = all(&controller).attachments;
    assert!(
        attachments.transfers.is_empty(),
        "forgetting the device must drop the previous identity's transfers"
    );
}

#[tokio::test]
async fn a_late_attachment_description_cannot_outlive_a_forgotten_identity() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.describe_entered = Some(Arc::clone(&entered));
    backend.describe_release = Some(Arc::clone(&release));
    backend.describe = Some(crate::app_state::backend::AttachmentDescriptor {
        name: "old.txt".into(),
        media_type: "text/plain".into(),
        size: 3,
        available: true,
    });
    let controller = AppController::new(Arc::new(backend));
    let describe = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::DescribeAttachment {
                    session: SessionRef::new("host-old", "session-old"),
                    attachment_ref: "att-old".into(),
                })
                .await
        })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    release.notify_one();
    describe
        .await
        .expect("describe task")
        .expect("describe result");

    assert!(
        all(&controller).attachments.descriptors.is_empty(),
        "a late metadata read must not restore the old identity's attachment"
    );
}

#[tokio::test]
async fn a_late_cloud_directory_does_not_cross_into_a_new_account() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-old".into(),
        display_name: "Old Host".into(),
        agent_count: 1,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".into(),
        observation: "observed".into(),
        enrollment_state: "enrolled".into(),
        pairing_eligible: false,
        device_access: "granted".into(),
        access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }]);
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out account a");
    {
        let mut account = crate::app_state::scenario::scenario_cloud_account();
        account.account_id = "account-b".into();
        account.workspace_id = "workspace-b".into();
        *backend.cloud_account.lock().expect("cloud account") = Some(account);
    }
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.account.expect("account b").account_id, "account-b");
    assert!(
        cloud.directory.is_empty(),
        "a late directory read from account A must not populate account B"
    );
}

#[tokio::test]
async fn a_late_cloud_directory_cannot_apply_an_intermediate_account_after_an_aba_switch() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-b".into(),
        display_name: "Host B".into(),
        agent_count: 1,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".into(),
        observation: "observed".into(),
        enrollment_state: "enrolled".into(),
        pairing_eligible: false,
        device_access: "granted".into(),
        access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }]);
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a2&state=d".into(),
        })
        .await
        .expect("sign in account a again");
    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account a").account_id,
        account_a.account_id
    );
    assert!(
        cloud.directory.is_empty(),
        "a directory read captured for the intermediate account must not populate A"
    );
}

#[tokio::test]
async fn shell_driven_aba_switch_fences_a_pending_account_read() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let status = |account: Option<crate::app_state::snapshot::CloudAccountProfile>,
                  signed_in: bool| {
        crate::app_state::backend::ShellStatus {
            signed_in,
            service: "whalerein_cloud".into(),
            cloud: crate::app_state::snapshot::CloudSnapshot {
                account,
                ..Default::default()
            },
            ..Default::default()
        }
    };
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-b".into(),
        display_name: "Host B".into(),
        agent_count: 1,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".into(),
        observation: "observed".into(),
        enrollment_state: "enrolled".into(),
        pairing_eligible: false,
        device_access: "granted".into(),
        access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }]);
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    // `refresh_shell` now applies only a status whose account matches the one
    // current when the load started, so a cross-account ABA can no longer be
    // driven through the controller. Apply the same shell-observed statuses
    // directly to keep the pending-read fence covered.
    for status in [
        status(None, false),
        status(Some(account_b), true),
        status(None, false),
        status(Some(account_a.clone()), true),
    ] {
        controller.shared.update(|state| state.shell.apply(status));
    }
    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account a").account_id,
        account_a.account_id
    );
    assert!(
        cloud.directory.is_empty(),
        "a read started before shell-driven account changes must not populate A"
    );
}

#[tokio::test]
async fn a_late_cloud_directory_error_does_not_outlive_sign_out() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    release.notify_one();
    let _ = directory.await.expect("directory task");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.error.is_none(),
        "a late directory failure must not be shown after sign-out"
    );
    assert!(cloud.account.is_none());
}

#[tokio::test]
async fn an_older_cloud_directory_failure_does_not_overwrite_a_newer_success() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_dir_hold_first = true;
    backend.cloud_dir_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Unavailable(
            "older directory read failed".into(),
        )),
        Ok(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
            host_id: "host-new".into(),
            display_name: "New Host".into(),
            displayed_online: false,
            can_remove: false,
            ..Default::default()
        }]),
    ])));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");

    let older = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("newer directory read");
    release.notify_one();
    older
        .await
        .expect("older task")
        .expect("older read outcome");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud
            .directory
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-new"]
    );
    assert!(
        cloud.error.is_none(),
        "an older directory failure must not replace the newer successful result"
    );
}

#[tokio::test]
async fn a_late_cloud_account_refresh_does_not_resurrect_a_sign_out() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_refresh_entered = Some(Arc::clone(&entered));
    backend.cloud_refresh_release = Some(Arc::clone(&release));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshCloudAccount).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_none(),
        "a late account refresh must not sign the user back in after sign-out"
    );
}

#[tokio::test]
async fn connecting_a_host_absent_from_the_cloud_directory_rejects_without_backend_io() {
    let mut backend = BarrierBackend::new();
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-loaded".into(),
        display_name: "Loaded Host".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");

    let error = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-absent".into(),
        })
        .await
        .expect_err("a Host outside the loaded directory cannot be connected");
    assert_eq!(error.code, ErrorCode::NotFound);
    assert_eq!(
        backend
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "validation must reject before the backend connect starts"
    );
}

#[tokio::test]
async fn a_signed_out_cloud_directory_refresh_requires_sign_in() {
    let mut backend = BarrierBackend::new();
    backend.cloud_sign_out_confirmed = false;
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-a".into(),
        display_name: "Host A".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("pending sign out");
    assert!(shell(&controller).cloud.account.is_none());

    let before = backend
        .cloud_dir_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    let error = controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect_err("a signed-out directory refresh must require sign-in");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(
        backend
            .cloud_dir_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        before,
        "a signed-out directory refresh must not reach the backend"
    );
}

#[tokio::test]
async fn connecting_a_host_in_a_pending_sign_out_review_rejects_without_backend_io() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_sign_out_confirmed = false;
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_dir_hold_first = true;
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-a".into(),
        display_name: "Host A".into(),
        enrolled: true,
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: Some("connect-a".into()),
        host_id: "host-a".into(),
        device_id: "device-a".into(),
        fingerprint: "ab".repeat(32),
    });
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("pending sign out");
    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    // A directory read started while signed in may settle into the retained
    // review state of the same account after a pending sign-out.
    let reviewing = shell(&controller).cloud;
    assert!(reviewing.account.is_none());
    assert!(reviewing.logout_pending);
    assert_eq!(
        reviewing
            .directory
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-a"]
    );

    let error = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-a".into(),
        })
        .await
        .expect_err("a signed-out review directory cannot connect a Host");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(
        backend
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a signed-out connect must reject before backend I/O"
    );
}

#[tokio::test]
async fn a_signed_out_cloud_account_sessions_refresh_requires_sign_in() {
    let mut backend = BarrierBackend::new();
    backend.cloud_sign_out_confirmed = true;
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    assert!(shell(&controller).cloud.account.is_none());
    assert!(!shell(&controller).cloud.logout_pending);

    let error = controller
        .dispatch(AppAction::CloudAccountSessions)
        .await
        .expect_err("a signed-out app-session listing must require sign-in");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(
        backend
            .cloud_sessions_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a signed-out listing must reject before backend I/O"
    );
}

#[tokio::test]
async fn a_signed_out_cloud_revoke_session_requires_sign_in() {
    let mut backend = BarrierBackend::new();
    backend.cloud_sign_out_confirmed = true;
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    assert!(shell(&controller).cloud.account.is_none());
    assert!(!shell(&controller).cloud.logout_pending);

    let error = controller
        .dispatch(AppAction::CloudRevokeSession {
            session_id: "session-other".into(),
        })
        .await
        .expect_err("a signed-out app-session revocation must require sign-in");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert_eq!(
        backend
            .cloud_revoke_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a signed-out revocation must reject before backend I/O"
    );
}

#[tokio::test]
async fn a_connect_refresh_cannot_be_overwritten_by_an_older_directory_failure() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_dir_hold_first = true;
    backend.cloud_dir_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Unavailable(
            "older directory read failed".into(),
        )),
    ])));
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-loaded".into(),
        display_name: "Loaded Host".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: Some("connect-a".into()),
        host_id: "host-a".into(),
        device_id: "device-a".into(),
        fingerprint: "ab".repeat(32),
    });
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller.shared.update(|state| {
        state.mutate_cloud(|cloud| {
            cloud.directory(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
                host_id: "host-a".into(),
                displayed_online: false,
                can_remove: false,
                ..Default::default()
            }]);
        });
    });

    let older = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-a".into(),
        })
        .await
        .expect("connect");
    release.notify_one();
    let _ = older.await.expect("older task");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud
            .directory
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-loaded"]
    );
    assert!(
        cloud.error.is_none(),
        "an older directory failure must not overwrite the connect refresh"
    );
}

#[tokio::test]
async fn a_late_cloud_auth_completion_does_not_sign_in_after_cancel() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_auth_entered = Some(Arc::clone(&entered));
    backend.cloud_auth_release = Some(Arc::clone(&release));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    let complete = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::CloudAuthComplete {
                    callback_url: "whalerein://auth/callback?code=a&state=b".into(),
                })
                .await
        })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudAuthCancel)
        .await
        .expect("cancel sign-in");
    release.notify_one();
    complete
        .await
        .expect("completion task")
        .expect("completion result");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_none(),
        "a late auth completion must not sign the user in after cancel"
    );
    assert!(cloud.auth_attempt.is_none());
}

#[tokio::test]
async fn a_late_cloud_connect_does_not_cross_into_a_new_account() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_connect_entered = Some(Arc::clone(&entered));
    backend.cloud_connect_release = Some(Arc::clone(&release));
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: Some("connect-a".into()),
        host_id: "host-a".into(),
        device_id: "device-a".into(),
        fingerprint: "ab".repeat(32),
    });
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-a".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("cloud directory");
    let connect = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::ConnectCloud {
                    host_id: "host-a".into(),
                })
                .await
        })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out account a");
    {
        let mut account = crate::app_state::scenario::scenario_cloud_account();
        account.account_id = "account-b".into();
        account.workspace_id = "workspace-b".into();
        *backend.cloud_account.lock().expect("cloud account") = Some(account);
    }
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    release.notify_one();
    connect
        .await
        .expect("connect task")
        .expect("connect result");

    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.account.expect("account b").account_id, "account-b");
    assert!(
        cloud.last_connect.is_none(),
        "a late Cloud connect from account A must not be shown under account B"
    );
}

#[tokio::test]
async fn a_late_cloud_sign_out_does_not_sign_out_a_new_account() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_signout_entered = Some(Arc::clone(&entered));
    backend.cloud_signout_release = Some(Arc::clone(&release));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let signout = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudSignOut).await })
    };
    entered.notified().await;

    {
        let mut account = crate::app_state::scenario::scenario_cloud_account();
        account.account_id = "account-b".into();
        account.workspace_id = "workspace-b".into();
        *backend.cloud_account.lock().expect("cloud account") = Some(account);
    }
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    release.notify_one();
    signout
        .await
        .expect("sign-out task")
        .expect("sign-out result");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.account.expect("account b").account_id,
        "account-b",
        "a late sign-out of account A must not sign out account B"
    );
}

#[tokio::test]
async fn forgetting_a_device_stops_the_backend_host_monitor() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-old".into()],
        })
        .await
        .expect("monitor");
    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    assert_eq!(
        backend
            .stop_host_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "forgetting the device must stop the backend Host monitor"
    );
}

#[tokio::test]
async fn diagnostics_clear_drops_the_capture() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::RefreshDiagnostics)
        .await
        .expect("diagnostics");
    assert!(all(&controller).diagnostics.capture_id.is_some());
    controller
        .dispatch(AppAction::ClearDiagnostics)
        .await
        .expect("clear diagnostics");
    let diagnostics = all(&controller).diagnostics;
    assert!(diagnostics.capture_id.is_none());
    assert!(diagnostics.summary.is_none());
    assert_eq!(diagnostics.document_bytes, 0);
}

#[tokio::test]
async fn a_clear_diagnostics_drops_an_inflight_refresh_result() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.diagnostics_entered = Some(Arc::clone(&entered));
    backend.diagnostics_release = Some(Arc::clone(&release));
    backend.diagnostics_capture = Some(crate::api::DiagnosticsSnapshot {
        schema: "whalerein/diagnostics/v1".into(),
        capture_id: "stale-capture".into(),
        capture_time_unix_ms: 1,
        bytes: b"stale report".to_vec(),
        text: "stale report".into(),
        summary: "stale".into(),
        redaction_fields: Vec::new(),
        last_failure_code: None,
        last_failure_layer: None,
        last_failure_stage: None,
        core_version: "0.1.0".into(),
        protocol_version: None,
        address: None,
        fields: Vec::new(),
        hosts: Vec::new(),
    });
    let controller = AppController::new(Arc::new(backend));
    let refresh = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshDiagnostics).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::ClearDiagnostics)
        .await
        .expect("clear diagnostics");
    release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");

    let diagnostics = all(&controller).diagnostics;
    assert!(diagnostics.capture_id.is_none());
    assert!(diagnostics.summary.is_none());
    assert_eq!(diagnostics.document_bytes, 0);
}

#[test]
fn scenario_summaries_cover_every_resolvable_id() {
    let summaries = crate::app_state::scenario::scenario_summaries();
    assert!(!summaries.is_empty());
    for summary in summaries {
        assert!(crate::app_state::scenario::scenario_by_id(summary.id).is_some());
    }
}

#[tokio::test]
async fn cloud_actions_project_attempt_account_sessions_and_directory() {
    let controller = AppController::for_scenario("conversation.idle-ready").expect("controller");
    let seeded = shell(&controller).cloud;
    assert!(seeded.account.is_some());
    assert!(!seeded.directory.is_empty());

    controller
        .dispatch(AppAction::CloudAuthStart {
            environment: "staging".to_owned(),
        })
        .await
        .expect("auth start");
    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.platform, "ios");
    assert_eq!(cloud.environment, "staging");
    assert!(cloud.auth_attempt.is_some());

    controller
        .dispatch(AppAction::CloudAuthRecover)
        .await
        .expect("recover");
    let cloud = shell(&controller).cloud;
    assert!(cloud.auth_attempt.is_none());
    assert!(cloud.account.is_some());

    controller
        .dispatch(AppAction::RefreshCloudAccount)
        .await
        .expect("refresh account");
    assert!(shell(&controller).cloud.account.is_some());
    assert!(!shell(&controller).cloud.logout_pending);

    controller
        .dispatch(AppAction::CloudAuthStartAndroid {
            environment: "production".to_owned(),
        })
        .await
        .expect("android auth start");
    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.platform, "android");
    assert!(cloud.auth_attempt.is_some());

    controller
        .dispatch(AppAction::CloudAuthCancel)
        .await
        .expect("cancel");
    assert!(shell(&controller).cloud.auth_attempt.is_none());

    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("complete");
    let cloud = shell(&controller).cloud;
    assert!(cloud.auth_attempt.is_none());
    assert!(cloud.account.is_some());

    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    let hosts = shell(&controller).cloud.directory;
    assert_eq!(hosts[0].host_id, "host-local");
    assert_eq!(hosts[0].device_access, "granted");

    controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("connect");
    let cloud = shell(&controller).cloud;
    assert!(cloud.connecting_host_id.is_none());
    assert_eq!(cloud.last_connect.expect("connect").host_id, "host-local");

    controller
        .dispatch(AppAction::CloudAccountSessions)
        .await
        .expect("sessions");
    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.sessions.len(), 2);
    assert_eq!(
        cloud.current_session_id.as_deref(),
        Some("session-scenario")
    );

    controller
        .dispatch(AppAction::CloudRevokeSession {
            session_id: "session-scenario".to_owned(),
        })
        .await
        .expect("revoke current");
    let cloud = shell(&controller).cloud;
    assert!(cloud.account.is_none());
    assert!(cloud.sessions.iter().any(|row| row.state == "revoked"));

    controller
        .dispatch(AppAction::CloudRevokeAllSessions)
        .await
        .expect("revoke all");
    assert!(shell(&controller).cloud.logout_pending);

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    // The deterministic backend reports a pending remote sign-out.
    assert!(shell(&controller).cloud.logout_pending);
    assert!(shell(&controller).cloud.account.is_none());
}

fn cloud_directory_host(
    host_id: &str,
    device_access: &str,
    online: bool,
) -> crate::app_state::snapshot::CloudDirectoryHostEntry {
    crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: host_id.to_owned(),
        display_name: format!("Host {host_id}"),
        agent_count: 0,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online,
        presence: if online { "online" } else { "offline" }.to_owned(),
        observation: "observed".to_owned(),
        enrollment_state: "enrolled".to_owned(),
        pairing_eligible: true,
        device_access: device_access.to_owned(),
        access: crate::app_state::snapshot::CloudHostAccess::default(),

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }
}

#[tokio::test]
async fn the_payload_free_cloud_sign_in_resolves_the_instance_environment() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_environment = Some("staging".to_owned());
    backend.cloud_attempt = Some(crate::app_state::snapshot::CloudAuthAttemptInfo {
        url: "https://login.example.test/authorize".to_owned(),
        attempt_id: "attempt-1".to_owned(),
    });
    let controller = AppController::new(Arc::new(backend));

    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("instance-derived auth start");
    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.platform, "ios");
    assert_eq!(cloud.environment, "staging");
    assert_eq!(cloud.phase, crate::app_state::CloudPhase::Starting);
    assert_eq!(
        cloud.auth_attempt.expect("attempt").attempt_id.as_str(),
        "attempt-1"
    );

    // A backend without a configured Cloud environment rejects the action
    // before creating any attempt state.
    let standalone = AppController::new(Arc::new(BarrierBackend::new()));
    let error = standalone
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect_err("no instance environment");
    assert_eq!(error.code, ErrorCode::Unsupported);
    assert!(shell(&standalone).cloud.auth_attempt.is_none());
}

#[tokio::test]
async fn a_confirmed_device_removal_retries_the_quota_blocked_connect_in_core() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_account =
        std::sync::Mutex::new(Some(crate::app_state::scenario::scenario_cloud_account()));
    backend.cloud_directory = Some(vec![cloud_directory_host("host-1", "absent", true)]);
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: None,
        host_id: "host-1".to_owned(),
        device_id: "device-1".to_owned(),
        fingerprint: "ab".repeat(32),
    });
    *backend.cloud_device_rows.lock().expect("devices") = vec![
        crate::app_state::snapshot::CloudClientDeviceInfo {
            client_id: "device-old".to_owned(),
            device_name: "Old iPhone".to_owned(),
            platform: "ios".to_owned(),
            state: "active".to_owned(),
            created_at: String::new(),
            last_seen_at: String::new(),
            is_current: false,
            state_kind: crate::app_state::CloudClientDeviceState::Active,
        },
        crate::app_state::snapshot::CloudClientDeviceInfo {
            client_id: "device-new".to_owned(),
            device_name: "This iPhone".to_owned(),
            platform: "ios".to_owned(),
            state: "active".to_owned(),
            created_at: String::new(),
            last_seen_at: String::new(),
            is_current: true,
            state_kind: crate::app_state::CloudClientDeviceState::Active,
        },
    ];
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);

    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    assert!(shell(&controller).cloud.directory_fresh);

    *calls.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::DeviceQuotaExceeded);
    let error = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-1".to_owned(),
        })
        .await
        .expect_err("workspace device quota");
    assert_eq!(error.code, ErrorCode::DeviceQuotaExceeded);
    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.removal_retry,
        Some(crate::app_state::CloudDeviceRemovalRetry {
            host_id: "host-1".to_owned(),
            state: crate::app_state::CloudDeviceRemovalRetryState::Waiting,
        })
    );
    assert!(cloud.last_connect.is_none());
    assert_eq!(
        calls
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // One Core revocation confirmation retries the connect; the shell issues
    // no second ConnectCloud.
    controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-old".to_owned(),
        })
        .await
        .expect("device removed and connect retried");
    let cloud = shell(&controller).cloud;
    assert!(cloud.removal_retry.is_none());
    assert_eq!(
        cloud.last_connect.expect("retried connect").host_id,
        "host-1"
    );
    assert_eq!(
        calls
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "Core retries exactly once after the confirmed removal"
    );
}

#[tokio::test]
async fn an_expired_cloud_session_ends_the_local_account_in_core() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_account =
        std::sync::Mutex::new(Some(crate::app_state::scenario::scenario_cloud_account()));
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("sign in");
    assert!(shell(&controller).cloud.account.is_some());

    *calls.cloud_failure.lock().expect("cloud failure") = Some(crate::api::CoreError::Unauthorized);
    // The shell never classifies this failure; Core retires the local account
    // in the same transition that reports it.
    let error = controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect_err("expired session");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    let cloud = shell(&controller).cloud;
    assert_eq!(cloud.phase, crate::app_state::CloudPhase::SignedOut);
    assert!(cloud.account.is_none());
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_DIRECTORY)
    );
}

#[tokio::test]
async fn a_stale_directory_read_never_marks_the_projection_fresh() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_account =
        std::sync::Mutex::new(Some(crate::app_state::scenario::scenario_cloud_account()));
    backend.cloud_dir_hold_first = true;
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    let mut queue = std::collections::VecDeque::new();
    queue.push_back(Ok(vec![cloud_directory_host("host-stale", "ready", true)]));
    backend.cloud_dir_sequence = Some(std::sync::Mutex::new(queue));
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("sign in");
    assert!(!shell(&controller).cloud.directory_fresh);

    // The first read is held while a newer read applies. When the older result
    // finally arrives Core drops it instead of marking the projection fresh.
    let stale = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;
    calls
        .cloud_dir_sequence
        .as_ref()
        .expect("sequence")
        .lock()
        .expect("sequence")
        .push_back(Ok(vec![cloud_directory_host("host-new", "ready", true)]));
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("newer directory");
    let snapshot = shell(&controller).cloud;
    assert!(snapshot.directory_fresh);
    assert_eq!(snapshot.directory[0].host_id, "host-new");

    release.notify_waiters();
    stale.await.expect("stale task").expect("stale read");
    let snapshot = shell(&controller).cloud;
    assert!(snapshot.directory_fresh);
    assert_eq!(snapshot.directory[0].host_id, "host-new");
}

#[tokio::test]
async fn a_failed_directory_read_clears_freshness() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_account =
        std::sync::Mutex::new(Some(crate::app_state::scenario::scenario_cloud_account()));
    backend.cloud_directory = Some(vec![cloud_directory_host("host-1", "ready", true)]);
    let backend = Arc::new(backend);
    let calls = Arc::clone(&backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    assert!(shell(&controller).cloud.directory_fresh);

    *calls.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::Unavailable("offline".to_owned()));
    let error = controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect_err("failed refresh");
    assert_eq!(error.code, ErrorCode::Unavailable);
    let snapshot = shell(&controller).cloud;
    assert!(!snapshot.directory_fresh);
    assert_eq!(snapshot.directory.len(), 1, "rows stay for context");
}

#[tokio::test]
async fn a_failed_directory_refresh_after_a_confirmed_connect_clears_freshness() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: Some("connect-a".into()),
        host_id: "host-a".into(),
        device_id: "device-a".into(),
        fingerprint: "ab".repeat(32),
    });
    // The first directory read describes the pre-connect grant; the
    // authoritative post-connect refresh fails.
    backend.cloud_dir_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Ok(vec![cloud_directory_host("host-a", "absent", true)]),
        Err(crate::api::CoreError::Unavailable("offline".into())),
    ])));
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    let snapshot = shell(&controller).cloud;
    assert!(snapshot.directory_fresh);
    assert_eq!(
        snapshot.directory[0].access,
        crate::app_state::CloudHostAccess::Eligible { online: true }
    );

    controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-a".into(),
        })
        .await
        .expect("connect");
    let snapshot = shell(&controller).cloud;
    assert_eq!(
        snapshot.last_connect.expect("confirmed connect").host_id,
        "host-a"
    );
    assert_eq!(
        snapshot.directory.len(),
        1,
        "the retained directory rows stay visible for context"
    );
    assert!(
        !snapshot.directory_fresh,
        "a failed post-connect directory read must not leave the pre-connect rows marked fresh"
    );
}

#[tokio::test]
async fn a_failed_directory_refresh_after_a_confirmed_removal_clears_freshness() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    let mut after = cloud_shell_status(account.clone());
    after.hosts.clear();
    backend.shell_after = Some(after);
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    // The initial read lists the computer; the post-removal refresh fails.
    backend.cloud_dir_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Ok(vec![cloud_directory_host("host-cloud", "ready", true)]),
        Err(crate::api::CoreError::Unavailable("offline".into())),
    ])));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    assert!(shell(&controller).cloud.directory_fresh);

    controller
        .dispatch(AppAction::CloudRemoveHost {
            host_id: "host-cloud".into(),
        })
        .await
        .expect("remove host");
    let cloud = shell(&controller).cloud;
    assert!(
        shell(&controller).hosts.is_empty(),
        "the confirmed removal still retires the local Host projection"
    );
    assert_eq!(
        cloud.directory.len(),
        1,
        "the retained directory rows stay visible for context"
    );
    assert!(
        !cloud.directory_fresh,
        "a failed post-removal directory read must not leave the removed row marked fresh"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_DIRECTORY)
    );
}

#[tokio::test]
async fn cloud_sign_out_and_relogin_clear_stale_host_connection_snapshots() {
    let (controller, _backend) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    controller.shared.update(|state| {
        state
            .shell
            .apply_connection(crate::api::ConnectionSnapshot {
                host_id: "host-local".to_owned(),
                state: crate::api::ConnectionState::Disconnected,
                code: Some("unauthorized".to_owned()),
                since_unix_ms: 1_700_000_000_000,
            });
    });
    let host = shell(&controller)
        .hosts
        .into_iter()
        .find(|row| row.host_id == "host-local")
        .expect("host present");
    assert_eq!(host.connection_code.as_deref(), Some("unauthorized"));

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");
    // Signing out drops Cloud-derived Hosts and their stale connections.
    assert!(shell(&controller).hosts.is_empty());

    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("relogin");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh after relogin");
    let host_after_relogin = shell(&controller)
        .hosts
        .into_iter()
        .find(|row| row.host_id == "host-local")
        .expect("host present after refresh");
    assert!(host_after_relogin.connection_code.is_none());

    // A stale connection recorded before a same-account relogin is also
    // cleared without dropping the Host.
    controller.shared.update(|state| {
        state
            .shell
            .apply_connection(crate::api::ConnectionSnapshot {
                host_id: "host-local".to_owned(),
                state: crate::api::ConnectionState::Disconnected,
                code: Some("unauthorized".to_owned()),
                since_unix_ms: 1_700_000_000_000,
            });
    });
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x2&state=y2".to_owned(),
        })
        .await
        .expect("same-account relogin");
    let host_after_same_relogin = shell(&controller)
        .hosts
        .into_iter()
        .find(|row| row.host_id == "host-local")
        .expect("host present after same-account relogin");
    assert!(host_after_same_relogin.connection_state.is_none());
    assert!(host_after_same_relogin.connection_code.is_none());
}

#[tokio::test]
async fn cloud_failures_are_scoped_to_the_operation_that_failed() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            cloud_failure: true,
            ..Default::default()
        },
    );
    let actions = [
        AppAction::CloudAuthStart {
            environment: "production".to_owned(),
        },
        AppAction::CloudAuthStartAndroid {
            environment: "production".to_owned(),
        },
        AppAction::CloudAuthRecover,
        AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        },
        AppAction::CloudAuthCancel,
        AppAction::CloudSignOut,
        AppAction::CloudAccountSessions,
        AppAction::CloudRevokeSession {
            session_id: "session-scenario".to_owned(),
        },
        AppAction::CloudRevokeAllSessions,
        AppAction::CloudDirectory,
        AppAction::ConnectCloud {
            host_id: "host-local".to_owned(),
        },
        AppAction::RevokeCloudHost {
            host_id: "host-local".to_owned(),
        },
    ];
    for action in actions {
        let error = controller
            .dispatch(action.clone())
            .await
            .expect_err("cloud failure");
        assert_eq!(error.code, ErrorCode::HostOffline, "{action:?}");
    }
    let cloud = shell(&controller).cloud;
    assert!(cloud.error.is_some());
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_REVOKE)
    );
}

#[tokio::test]
async fn a_revoked_cloud_refresh_clears_the_local_account() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            cloud_unauthorized: true,
            ..Default::default()
        },
    );
    let error = controller
        .dispatch(AppAction::RefreshCloudAccount)
        .await
        .expect_err("revoked");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    let cloud = shell(&controller).cloud;
    assert!(cloud.account.is_none());
    assert!(
        !cloud.logout_pending,
        "a revoked or expired session has nothing left to sign out remotely"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_ACCOUNT)
    );
}

#[tokio::test]
async fn a_lost_cloud_completion_recovers_automatically_in_core() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            cloud_auth_complete_timeout: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::CloudAuthStart {
            environment: "production".to_owned(),
        })
        .await
        .expect("auth start");
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("Core recovers an uncertain completion automatically");
    let cloud = shell(&controller).cloud;
    assert!(cloud.auth_attempt.is_none());
    assert!(cloud.account.is_some());
}

fn cloud_auth_recovery_backend() -> BarrierBackend {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_environment = Some("production".to_owned());
    backend.cloud_attempt = Some(crate::app_state::snapshot::CloudAuthAttemptInfo {
        url: "https://login.example.test/authorize?state=state-1".to_owned(),
        attempt_id: "attempt-1".to_owned(),
    });
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    backend
}

#[tokio::test]
async fn cloud_auth_recovery_policy_lives_in_core_for_complete_and_retry_start() {
    use std::sync::atomic::Ordering;

    // 1. Uncertain completion whose immediate recovery also fails keeps the
    //    pending attempt; retrying CloudAuthStartFromInstance recovers it
    //    instead of replacing the attempt credential.
    let backend = Arc::new(cloud_auth_recovery_backend());
    *backend.cloud_complete_error.lock().expect("complete") =
        Some(|| crate::api::CoreError::Timeout);
    *backend.cloud_recover_error.lock().expect("recover") = Some(|| crate::api::CoreError::Timeout);
    let controller = AppController::new(backend.clone());

    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("initial start");
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 0);

    let err = controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=c&state=s".to_owned(),
        })
        .await
        .expect_err("uncertain completion and recovery fail");
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(backend.cloud_complete_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 1);
    assert!(
        shell(&controller).cloud.auth_attempt.is_some(),
        "pending attempt must survive uncertain recovery failure"
    );

    // Retrying start while still offline must NOT replace the pending attempt.
    let err = controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect_err("still uncertain");
    assert_eq!(err.code, ErrorCode::Timeout);
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 2);
    assert!(shell(&controller).cloud.auth_attempt.is_some());

    // Connectivity returns: retrying start recovers the pending attempt
    // without starting a new OAuth attempt.
    *backend.cloud_recover_error.lock().expect("recover") = None;
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("retry start recovers pending attempt");
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 3);
    let cloud = shell(&controller).cloud;
    assert!(cloud.auth_attempt.is_none());
    assert!(cloud.account.is_some());
    assert_eq!(cloud.phase, crate::app_state::CloudPhase::SignedIn);

    // 2. Definitive rejection during completion is not recovered and clears
    //    the pending attempt.
    let backend = Arc::new(cloud_auth_recovery_backend());
    *backend.cloud_complete_error.lock().expect("complete") =
        Some(|| crate::api::CoreError::Unauthorized);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("start");
    let err = controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=c&state=s".to_owned(),
        })
        .await
        .expect_err("definitive rejection");
    assert_eq!(err.code, ErrorCode::Unauthorized);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 0);
    assert!(shell(&controller).cloud.auth_attempt.is_none());

    // 3. An unrecoverable pending attempt (definitive recovery rejection)
    //    falls through to a fresh start instead of blocking sign-in.
    let backend = Arc::new(cloud_auth_recovery_backend());
    *backend.cloud_complete_error.lock().expect("complete") =
        Some(|| crate::api::CoreError::Timeout);
    *backend.cloud_recover_error.lock().expect("recover") =
        Some(|| crate::api::CoreError::Unauthorized);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("initial start");
    let _ = controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=c&state=s".to_owned(),
        })
        .await
        .expect_err("timeout");
    assert!(shell(&controller).cloud.auth_attempt.is_some());

    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("unrecoverable pending attempt falls through to fresh start");
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 2);
    assert!(shell(&controller).cloud.auth_attempt.is_some());

    // 4. When recovery definitively rejects a pending attempt and the fallback
    //    fresh start also fails, the dead pending attempt is cleared so the
    //    next start does not retry recovering it.
    let backend = Arc::new(cloud_auth_recovery_backend());
    *backend.cloud_complete_error.lock().expect("complete") =
        Some(|| crate::api::CoreError::Timeout);
    *backend.cloud_recover_error.lock().expect("recover") =
        Some(|| crate::api::CoreError::Unauthorized);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("initial start");
    let _ = controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=c&state=s".to_owned(),
        })
        .await
        .expect_err("timeout");
    assert!(shell(&controller).cloud.auth_attempt.is_some());

    *backend.cloud_start_error.lock().expect("start") =
        Some(|| crate::api::CoreError::Unavailable("start failed".to_owned()));
    let err = controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect_err("fallback start fails");
    assert_eq!(err.code, ErrorCode::Unavailable);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 2);
    assert!(
        shell(&controller).cloud.auth_attempt.is_none(),
        "dead pending attempt must be cleared after definitive recovery rejection"
    );

    *backend.cloud_start_error.lock().expect("start") = None;
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("next start skips dead recovery and starts fresh");
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 3);
    assert!(shell(&controller).cloud.auth_attempt.is_some());
}

#[tokio::test]
async fn cloud_actions_reject_invalid_input_before_io() {
    let controller = AppController::for_scenario("conversation.idle-ready").expect("controller");
    for action in [
        AppAction::CloudAuthStart {
            environment: "bad\u{0}".to_owned(),
        },
        AppAction::CloudAuthComplete {
            callback_url: String::new(),
        },
        AppAction::CloudRevokeSession {
            session_id: String::new(),
        },
        AppAction::ConnectCloud {
            host_id: "bad\u{0}".to_owned(),
        },
    ] {
        let error = controller.dispatch(action).await.expect_err("invalid");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }
}

#[tokio::test]
async fn pairing_prompt_approve_projects_the_host_and_outcome() {
    let controller = AppController::for_scenario("conversation.idle-ready").expect("controller");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    let prompt = prompt.prompt.expect("prompt");
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    assert_eq!(prompt.host_id, scenario.host_id);
    assert_eq!(prompt.fingerprint, "ab".repeat(32));
    assert_eq!(
        prompt.expires_at_unix_ms,
        scenario.now_unix_ms + crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS as i64
    );
    assert!(!prompt.fingerprint_display.is_empty());
    assert_eq!(prompt.display_name, "Studio Mac");

    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some(prompt.fingerprint.clone()),
        })
        .await
        .expect("approve");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    assert!(!pairing.loading);
    assert!(pairing.prompt.is_none());
    let outcome = pairing.outcome.expect("outcome");
    assert_eq!(outcome.host_id.as_deref(), Some(scenario.host_id.as_str()));
    assert!(outcome.code.is_none());
    assert!(outcome.failure.is_none());
}

#[tokio::test]
async fn revoked_action_projects_shell_access_and_returns_error() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            session_list_revoked: true,
            ..Default::default()
        },
    );
    assert_eq!(shell(&controller).access, AccessState::None);

    let error = controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect_err("a revoked Host read must keep returning its error");
    assert_eq!(error.code, ErrorCode::Revoked);
    assert_eq!(shell(&controller).access, AccessState::Revoked);
}

#[tokio::test]
async fn a_device_revoked_authority_failure_projects_access_revoked() {
    // Cloud `device_revoked` (and old-Cloud unscoped `scope_revoked`) maps to
    // the global `CoreError::Revoked` on the command path. The controller must
    // keep returning that error and project it as AccessState::Revoked.
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            send_revoked: true,
            ..Default::default()
        },
    );
    assert_eq!(shell(&controller).access, AccessState::None);

    let error = controller
        .dispatch(AppAction::SendMessage {
            text: "hello".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect_err("a revoked authority must keep returning its error");
    assert_eq!(error.code, ErrorCode::Revoked);
    assert_eq!(shell(&controller).access, AccessState::Revoked);
}

#[tokio::test]
async fn a_host_scoped_revocation_keeps_sibling_hosts_usable() {
    // Cloud `scope_revoked` with `scope: "host"` maps to the non-global
    // `CoreError::HostRejected`. Only the addressed Host grant is denied:
    // the shell must not enter the global revoked state, and a sibling Host
    // must remain selectable.
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        hosts: vec![
            crate::api::HostInfo {
                host_id: "host-a".into(),
                display_name: "Host A".into(),
                online: true,
                ..crate::api::HostInfo::default()
            },
            crate::api::HostInfo {
                host_id: "host-b".into(),
                display_name: "Host B".into(),
                online: true,
                ..crate::api::HostInfo::default()
            },
        ],
        ..crate::app_state::backend::ShellStatus::default()
    });
    backend.send_failure = SendFailure::HostRejected;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    assert_eq!(shell(&controller).hosts.len(), 2);

    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-a", "session-a"),
        })
        .await
        .expect("open host-a conversation");
    let send = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SendMessage {
                    text: "hello".to_owned(),
                    delivery: AppDeliveryChoice::Send,
                })
                .await
        })
    };
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let error = send
        .await
        .expect("join send")
        .expect_err("a host-scoped rejection must keep returning its error");
    assert_eq!(error.code, ErrorCode::HostRejected);
    assert_eq!(
        shell(&controller).access,
        AccessState::None,
        "a host-scoped rejection must not set global AccessState::Revoked"
    );
    assert_eq!(
        shell(&controller).hosts.len(),
        2,
        "sibling Hosts must remain in the shell"
    );

    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-b".into()),
        })
        .await
        .expect("sibling Host remains selectable");
    assert_eq!(shell(&controller).active_host.as_deref(), Some("host-b"));
}

#[tokio::test]
async fn a_session_scoped_rejection_requires_reauth_without_global_revocation() {
    // Cloud `scope_revoked` with `scope: "session"` maps to
    // `CoreError::AuthenticationRequired`. The shell must offer re-auth while
    // keeping the Device identity and sibling Hosts intact, not enter the
    // global `AccessState::Revoked` state.
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        hosts: vec![
            crate::api::HostInfo {
                host_id: "host-a".into(),
                display_name: "Host A".into(),
                online: true,
                ..crate::api::HostInfo::default()
            },
            crate::api::HostInfo {
                host_id: "host-b".into(),
                display_name: "Host B".into(),
                online: true,
                ..crate::api::HostInfo::default()
            },
        ],
        ..crate::app_state::backend::ShellStatus::default()
    });
    backend.send_failure = SendFailure::AuthenticationRequired;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    assert_eq!(shell(&controller).hosts.len(), 2);

    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-a", "session-a"),
        })
        .await
        .expect("open host-a conversation");
    let send = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SendMessage {
                    text: "hello".to_owned(),
                    delivery: AppDeliveryChoice::Send,
                })
                .await
        })
    };
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let error = send
        .await
        .expect("join send")
        .expect_err("a session-scoped rejection must keep returning its error");
    assert_eq!(error.code, ErrorCode::AuthenticationRequired);
    assert_eq!(
        shell(&controller).access,
        AccessState::None,
        "session re-auth must not set global AccessState::Revoked"
    );
    assert_eq!(
        shell(&controller).hosts.len(),
        2,
        "the Device identity and sibling Hosts must remain"
    );
    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-b".into()),
        })
        .await
        .expect("sibling Host remains selectable");
    assert_eq!(shell(&controller).active_host.as_deref(), Some("host-b"));
}

#[tokio::test]
async fn protocol_incompatible_action_projects_upgrade_required() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            shell_protocol_incompatible: true,
            ..Default::default()
        },
    );

    let error = controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect_err("an incompatible shell read must keep returning its error");
    assert_eq!(error.code, ErrorCode::ProtocolIncompatible);
    match shell(&controller).access {
        AccessState::UpgradeRequired(error) => {
            assert_eq!(error.code, ErrorCode::ProtocolIncompatible);
        }
        other => panic!("expected UpgradeRequired, got {other:?}"),
    }
}

#[tokio::test]
async fn an_authoritative_shell_load_clears_the_access_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            session_list_revoked: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect_err("seed revoked access");
    assert_eq!(shell(&controller).access, AccessState::Revoked);

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("a successful authoritative shell load");
    assert_eq!(shell(&controller).access, AccessState::None);
}

#[tokio::test]
async fn an_unhealthy_device_grant_keeps_the_access_failure_after_a_shell_load() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            session_list_revoked: true,
            shell_device_access: Some("revoked".to_owned()),
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect_err("seed revoked access");
    assert_eq!(shell(&controller).access, AccessState::Revoked);

    // `RefreshShell` succeeds and the shell reports paired/signed-in, but the
    // device grant itself is still revoked: this is not a recovery.
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("the shell load itself succeeds");
    assert_eq!(shell(&controller).access, AccessState::Revoked);
}

#[tokio::test]
async fn a_confirmed_pairing_clears_the_access_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            session_list_revoked: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect_err("seed revoked access");
    assert_eq!(shell(&controller).access, AccessState::Revoked);

    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start pairing");
    let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some())
        .await
        .prompt
        .expect("pairing prompt");
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some(prompt.fingerprint),
        })
        .await
        .expect("approve pairing");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("pairing outcome");
    assert!(outcome.code.is_none());
    assert!(outcome.failure.is_none());
    assert_eq!(shell(&controller).access, AccessState::None);
}

#[tokio::test]
async fn an_ordinary_failure_does_not_change_the_access_state() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            session_list_revoked: true,
            interrupt_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect_err("seed revoked access");
    assert_eq!(shell(&controller).access, AccessState::Revoked);

    let error = controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect_err("rejected interrupt");
    assert_eq!(error.code, ErrorCode::HostRejected);
    assert_eq!(
        shell(&controller).access,
        AccessState::Revoked,
        "an ordinary recoverable failure must not change the access state"
    );
}

#[tokio::test]
async fn pairing_reject_reports_cancelled_without_a_host() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingDecide {
            approved: false,
            expected_fingerprint: None,
        })
        .await
        .expect("reject");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("outcome");
    assert!(outcome.host_id.is_none());
    assert_eq!(outcome.code.as_deref(), Some("cancelled"));
    assert_eq!(outcome.failure, Some(PairingFailure::Cancelled));
}

#[tokio::test]
async fn pairing_cancel_clears_the_prompt_and_allows_a_new_attempt() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect("cancel");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    assert!(pairing.prompt.is_none());
    let outcome = pairing.outcome.expect("outcome");
    assert_eq!(outcome.code.as_deref(), Some("cancelled"));
    assert_eq!(outcome.failure, Some(PairingFailure::Cancelled));

    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("retry after cancel");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect("cancel retry");
}

#[tokio::test(start_paused = true)]
async fn pairing_decision_timeout_rejects_the_prompt() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    tokio::time::advance(Duration::from_millis(
        crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS + 1,
    ))
    .await;
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    assert!(pairing.prompt.is_none());
    let outcome = pairing.outcome.expect("outcome");
    assert!(outcome.host_id.is_none());
    assert_eq!(outcome.code.as_deref(), Some("timeout"));
    assert_eq!(outcome.failure, Some(PairingFailure::Timeout));
}

#[tokio::test(start_paused = true)]
async fn pairing_approval_is_not_timed_out_while_its_commit_is_in_flight() {
    let commit_delay = crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS + 5_000;
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            pairing_commit_delay_ms: commit_delay,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect("approve");
    // Let the backend receive the decision and enter its commit delay before
    // virtual time advances.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    tokio::time::advance(Duration::from_millis(
        crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS + 1,
    ))
    .await;
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let pending = pairing(&controller);
    assert!(
        pending.outcome.is_none(),
        "an approved pairing was timed out while its commit was still in flight: {:?}",
        pending.outcome
    );
    tokio::time::advance(Duration::from_millis(
        commit_delay - crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS + 1,
    ))
    .await;
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("outcome");
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    assert_eq!(outcome.host_id.as_deref(), Some(scenario.host_id.as_str()));
    assert!(outcome.code.is_none());
    assert!(outcome.failure.is_none());
}

#[tokio::test(start_paused = true)]
async fn pairing_start_timeout_fences_the_attempt_for_a_retry() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            pairing_silent: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    // Let the supervisor register its prompt window before advancing.
    tokio::time::sleep(Duration::from_millis(1)).await;
    tokio::time::advance(Duration::from_millis(
        crate::app_state::policy::PAIRING_PROMPT_TIMEOUT_MS + 1,
    ))
    .await;
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("outcome");
    assert_eq!(outcome.code.as_deref(), Some("timeout"));
    assert_eq!(outcome.failure, Some(PairingFailure::Timeout));

    // A timed-out attempt never delivered a prompt, so a retry must not be
    // refused as a conflict.
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("retry");
    controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect("cancel");
}

#[tokio::test]
async fn pairing_inputs_and_conflicts_are_typed() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    for invitation in [
        String::new(),
        "x".repeat(crate::app_state::policy::MAX_INVITATION_BYTES + 1),
    ] {
        let error = controller
            .dispatch(AppAction::PairingStart { invitation })
            .await
            .expect_err("invalid invitation");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }
    let error = controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect_err("no attempt");
    assert_eq!(error.code, ErrorCode::Conflict);

    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    let error = controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect_err("already running");
    assert_eq!(error.code, ErrorCode::Conflict);

    let error = controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some("zz".to_owned()),
        })
        .await
        .expect_err("malformed fingerprint");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert!(pairing(&controller).prompt.is_some());

    // The pending prompt still answers normally after the malformed call.
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect("approve");
    wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let error = controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect_err("already answered");
    assert_eq!(error.code, ErrorCode::Conflict);
}

#[tokio::test]
async fn forgetting_the_device_aborts_a_pending_pairing() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::ForgetLocalDevice)
        .await
        .expect("forget");
    let pairing = pairing(&controller);
    assert!(pairing.prompt.is_none());
    assert!(pairing.outcome.is_none());
    assert!(!pairing.loading);
}

#[tokio::test]
async fn pairing_failure_before_the_prompt_is_terminal() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            pairing_fails: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    assert!(pairing.prompt.is_none());
    let outcome = pairing.outcome.expect("outcome");
    assert_eq!(outcome.code.as_deref(), Some("unavailable"));
    assert_eq!(outcome.failure, Some(PairingFailure::Unavailable));
}

#[tokio::test]
async fn pairing_expected_fingerprint_mismatch_is_reported() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some("cd".repeat(32)),
        })
        .await
        .expect("decide");
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("outcome");
    assert_eq!(outcome.code.as_deref(), Some("host_fingerprint_mismatch"));
    assert_eq!(outcome.failure, Some(PairingFailure::FingerprintMismatch));
}

#[tokio::test]
async fn pairing_start_rejects_a_cloud_instance_before_any_transition() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let controller = AppController::new(Arc::new(backend));

    let error = controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect_err("a Cloud instance cannot pair from an invitation");
    assert_eq!(error.code, ErrorCode::InvalidInput);

    // Let any supervisor the dispatch may have spawned run: the rejection must
    // not publish a pairing transition, prompt or terminal outcome.
    tokio::task::yield_now().await;
    let snapshot = pairing(&controller);
    assert!(!snapshot.loading);
    assert!(snapshot.prompt.is_none());
    assert!(snapshot.outcome.is_none());

    // No attempt was registered, so a decision reports the idle conflict
    // instead of answering a phantom prompt.
    let error = controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect_err("no attempt was started");
    assert_eq!(error.code, ErrorCode::Conflict);
}

/// Invitation that passes the shell-facing grammar (token >= 8 bytes).
const SUBMITTABLE_INVITATION: &str =
    "whalerein://pair?v=1&access=https%3A%2F%2Faccess.example&host=host-local&token=fixturetoken1234";

#[tokio::test]
async fn pairing_submit_starts_the_attempt_and_publishes_loading() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingSubmit {
            uri: SUBMITTABLE_INVITATION.to_owned(),
        })
        .await
        .expect("submit");
    // The attempt is registered before the dispatch returns, so the shell can
    // render one busy projection without waiting for the prompt.
    assert!(pairing(&controller).loading);
    let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some())
        .await
        .prompt
        .expect("prompt");
    assert_eq!(prompt.host_id, "host-local");
    assert_eq!(prompt.fingerprint, "ab".repeat(32));
    controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect("cancel");
}

#[tokio::test]
async fn pairing_submit_parses_the_shell_grammar_and_reaches_the_prompt() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingSubmit {
            uri: "whalerein://pair?access=https%3A%2F%2Faccess.whalerein.test&token=fixturetoken1234&host=host-local".to_owned(),
        })
        .await
        .expect("submit");
    let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some())
        .await
        .prompt
        .expect("prompt");
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some(prompt.fingerprint),
        })
        .await
        .expect("approve");
    let outcome = wait_pairing(&controller, |pairing| pairing.outcome.is_some())
        .await
        .outcome
        .expect("outcome");
    assert_eq!(outcome.host_id.as_deref(), Some("host-local"));
    assert!(outcome.code.is_none());
    assert!(outcome.failure.is_none());
}

#[tokio::test]
async fn pairing_submit_parse_failure_projects_one_typed_outcome() {
    for (uri, failure, code) in [
        ("", PairingFailure::Empty, "invitation_empty"),
        (
            "not a link",
            PairingFailure::Malformed,
            "invitation_malformed",
        ),
        (
            "ftp://pair?token=abcdefgh123",
            PairingFailure::UnsupportedScheme,
            "invitation_unsupported_scheme",
        ),
        (
            "whalerein://pair?access=https%3A%2F%2Fhost.example",
            PairingFailure::MissingToken,
            "invitation_missing_token",
        ),
        (
            "whalerein://pair?access=not-a-url&token=abcdefgh123",
            PairingFailure::InvalidAccessUrl,
            "invitation_invalid_access_url",
        ),
        (
            "whalerein://pair?access=https%3A%2F%2Fhost.example&token=short",
            PairingFailure::Malformed,
            "invitation_malformed",
        ),
    ] {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        // A parse failure is a projection, never a dispatch error.
        controller
            .dispatch(AppAction::PairingSubmit {
                uri: uri.to_owned(),
            })
            .await
            .expect("a parse failure must not be a dispatch error");
        let snapshot = pairing(&controller);
        assert!(
            !snapshot.loading,
            "{uri:?} must not leave the attempt loading"
        );
        assert!(
            snapshot.prompt.is_none(),
            "{uri:?} must not publish a prompt"
        );
        let outcome = snapshot.outcome.expect("terminal outcome");
        assert!(outcome.host_id.is_none(), "{uri:?}");
        assert_eq!(outcome.code.as_deref(), Some(code), "{uri:?}");
        assert_eq!(outcome.failure, Some(failure), "{uri:?}");
        // No attempt was registered: a decision reports the idle conflict.
        let error = controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: None,
            })
            .await
            .expect_err("no attempt");
        assert_eq!(error.code, ErrorCode::Conflict);
    }
}

#[tokio::test]
async fn pairing_submit_projects_an_expired_invitation() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let now_seconds = controller.now_unix_ms() / 1000;
    controller
        .dispatch(AppAction::PairingSubmit {
            uri: format!(
                "whalerein://pair?access=https%3A%2F%2Fhost.example&token=abcdefgh12345&exp={}",
                now_seconds - 1
            ),
        })
        .await
        .expect("submit");
    let outcome = pairing(&controller).outcome.expect("outcome");
    assert_eq!(outcome.failure, Some(PairingFailure::Expired));
    assert_eq!(outcome.code.as_deref(), Some("invitation_expired"));
}

#[tokio::test]
async fn pairing_submit_conflicts_while_an_attempt_is_running() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::PairingSubmit {
            uri: SUBMITTABLE_INVITATION.to_owned(),
        })
        .await
        .expect("submit");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    let error = controller
        .dispatch(AppAction::PairingSubmit {
            uri: SUBMITTABLE_INVITATION.to_owned(),
        })
        .await
        .expect_err("a running attempt owns the projection");
    assert_eq!(error.code, ErrorCode::Conflict);
    // The live prompt survives the refused submission.
    assert!(pairing(&controller).prompt.is_some());
    controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect("cancel");
}

#[tokio::test]
async fn pairing_submit_rejects_a_cloud_instance_before_any_transition() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let controller = AppController::new(Arc::new(backend));
    let error = controller
        .dispatch(AppAction::PairingSubmit {
            uri: SUBMITTABLE_INVITATION.to_owned(),
        })
        .await
        .expect_err("a Cloud instance cannot pair from an invitation");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    tokio::task::yield_now().await;
    let snapshot = pairing(&controller);
    assert!(!snapshot.loading);
    assert!(snapshot.prompt.is_none());
    assert!(snapshot.outcome.is_none());
}

#[tokio::test]
async fn pairing_submit_failure_carries_the_typed_classification() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            pairing_fails: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::PairingSubmit {
            uri: SUBMITTABLE_INVITATION.to_owned(),
        })
        .await
        .expect("submit");
    let outcome = wait_pairing(&controller, |pairing| pairing.outcome.is_some())
        .await
        .outcome
        .expect("outcome");
    assert_eq!(outcome.code.as_deref(), Some("unavailable"));
    assert_eq!(outcome.failure, Some(PairingFailure::Unavailable));
}

#[tokio::test]
async fn fixed_clock_and_scenario_backend_are_exposed() {
    let controller = AppController::for_scenario("conversation.idle-ready").expect("controller");
    controller
        .dispatch(AppAction::SendMessage {
            text: "hello".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("send");
    assert_eq!(controller.now_unix_ms(), 1_700_000_500_000);
    let _: Arc<dyn CoreBackend> = Arc::new(
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready")
            .map(ScenarioBackend::new)
            .expect("scenario"),
    );
}

#[derive(Clone, Copy, PartialEq, Eq)]
enum SendFailure {
    None,
    Error,
    Timeout,
    Quota,
    HostRejected,
    AuthenticationRequired,
}

/// Host-monitor channels injected by the catalog tests. The connection sender
/// stays alive so the monitor task does not observe its stream closing.
struct HostMonitorChannels {
    connections: tokio::sync::mpsc::Sender<crate::api::ConnectionSnapshot>,
    catalog: tokio::sync::mpsc::Sender<(String, u64)>,
}

struct BarrierBackend {
    service: crate::api::ClientService,
    shell_entered: Option<Arc<tokio::sync::Notify>>,
    shell_release: Option<Arc<tokio::sync::Notify>>,
    shell_first: Option<crate::app_state::backend::ShellStatus>,
    shell_after: Option<crate::app_state::backend::ShellStatus>,
    shell_sequence: Option<
        std::sync::Mutex<std::collections::VecDeque<crate::app_state::backend::ShellStatus>>,
    >,
    shell_calls: std::sync::atomic::AtomicUsize,
    sessions_entered: Option<Arc<tokio::sync::Notify>>,
    sessions_release: Option<Arc<tokio::sync::Notify>>,
    sessions: Option<crate::api::SessionList>,
    /// Page returned for a request carrying a cursor (load-more). `None`
    /// reuses `sessions`, keeping existing single-page tests unchanged.
    session_more: Option<crate::api::SessionList>,
    /// Return `SnapshotRequired` for any page request that carries a cursor.
    session_page_snapshot_required: bool,
    /// Hold page requests with this cursor at the session barrier; `None` holds
    /// every page request.
    session_page_hold_cursor: Option<String>,
    session_page_calls: std::sync::atomic::AtomicUsize,
    /// Cursor received by each page request, in call order.
    session_page_cursors: std::sync::Mutex<Vec<Option<String>>>,
    /// Number of page requests that reached their completion point, including
    /// failures. Lets a test hold the agent catalog while the page is already
    /// back from the backend.
    session_page_completed: std::sync::atomic::AtomicUsize,
    /// Scripted page responses, consumed in call order before the fixed
    /// `sessions`/`session_more` fixtures.
    session_page_script: std::sync::Mutex<std::collections::VecDeque<crate::api::SessionList>>,
    session_agents_calls: std::sync::atomic::AtomicUsize,
    session_agents_entered: Option<Arc<tokio::sync::Notify>>,
    session_agents_release: Option<Arc<tokio::sync::Notify>>,
    /// Hold this zero-based `load_session_agents` call at the agent barrier.
    session_agents_hold_call: Option<usize>,
    /// Scripted `load_session_agents` results, consumed in call order.
    session_agents_script: std::sync::Mutex<
        std::collections::VecDeque<crate::api::CoreResult<Vec<crate::api::SourceInstance>>>,
    >,
    /// Ordered `page_start:N` / `page_done:N` / `agents_start:N` /
    /// `agents_done:N` events for call-order assertions.
    session_events: Arc<std::sync::Mutex<Vec<String>>>,
    describe_entered: Option<Arc<tokio::sync::Notify>>,
    describe_release: Option<Arc<tokio::sync::Notify>>,
    describe: Option<crate::app_state::backend::AttachmentDescriptor>,
    cloud_dir_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_dir_release: Option<Arc<tokio::sync::Notify>>,
    cloud_dir_hold_first: bool,
    cloud_dir_calls: std::sync::atomic::AtomicUsize,
    cloud_dir_sequence: Option<
        std::sync::Mutex<
            std::collections::VecDeque<
                crate::api::CoreResult<Vec<crate::app_state::snapshot::CloudDirectoryHostEntry>>,
            >,
        >,
    >,
    cloud_directory: Option<Vec<crate::app_state::snapshot::CloudDirectoryHostEntry>>,
    /// Configured Cloud environment reported by the opened instance.
    cloud_environment: Option<String>,
    cloud_attempt: Option<crate::app_state::snapshot::CloudAuthAttemptInfo>,
    cloud_refresh_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_refresh_release: Option<Arc<tokio::sync::Notify>>,
    cloud_connect_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_connect_release: Option<Arc<tokio::sync::Notify>>,
    cloud_connect: Option<crate::app_state::snapshot::CloudConnectOutcome>,
    cloud_connect_calls: std::sync::atomic::AtomicUsize,
    cloud_sessions_calls: std::sync::atomic::AtomicUsize,
    cloud_sessions_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_sessions_release: Option<Arc<tokio::sync::Notify>>,
    cloud_sessions_hold_call: Option<usize>,
    cloud_sessions_rows: std::sync::Mutex<Vec<crate::app_state::snapshot::CloudAccountSessionInfo>>,
    cloud_revoke_calls: std::sync::atomic::AtomicUsize,
    cloud_auth_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_auth_release: Option<Arc<tokio::sync::Notify>>,
    cloud_start_calls: std::sync::atomic::AtomicUsize,
    cloud_complete_calls: std::sync::atomic::AtomicUsize,
    cloud_recover_calls: std::sync::atomic::AtomicUsize,
    /// Durable native pending-attempt slot in the fake Core: set by start,
    /// cleared on success or a definitive rejection, kept through uncertain
    /// completion/recovery failures so a fresh controller can observe it.
    cloud_auth_pending: std::sync::atomic::AtomicBool,
    cloud_complete_error: std::sync::Mutex<Option<fn() -> crate::api::CoreError>>,
    cloud_recover_error: std::sync::Mutex<Option<fn() -> crate::api::CoreError>>,
    cloud_start_error: std::sync::Mutex<Option<fn() -> crate::api::CoreError>>,
    cloud_signout_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_signout_release: Option<Arc<tokio::sync::Notify>>,
    cloud_sign_out_confirmed: bool,
    cloud_account: std::sync::Mutex<Option<crate::app_state::snapshot::CloudAccountProfile>>,
    cloud_device_rows: std::sync::Mutex<Vec<crate::app_state::snapshot::CloudClientDeviceInfo>>,
    cloud_devices_calls: std::sync::atomic::AtomicUsize,
    cloud_devices_entered: Option<Arc<tokio::sync::Notify>>,
    cloud_devices_release: Option<Arc<tokio::sync::Notify>>,
    cloud_devices_hold_call: Option<usize>,
    cloud_revoke_device_calls: std::sync::atomic::AtomicUsize,
    /// Treat a revoke of a client not marked current as ending this session.
    cloud_revoke_device_ends_session: std::sync::atomic::AtomicBool,
    cloud_revoke_device_session_ended: std::sync::atomic::AtomicBool,
    cloud_connect_revoked: bool,
    /// One-shot error consumed only by `connect_cloud`; lets a retry connect
    /// fail with a dedicated error after the initial connect consumed
    /// `cloud_failure` and without affecting the intervening device revoke.
    cloud_connect_error: std::sync::Mutex<Option<crate::api::CoreError>>,
    /// One-shot Cloud operation failure injected by authentication-loss tests.
    cloud_failure: std::sync::Mutex<Option<crate::api::CoreError>>,
    forget_device_conflict: bool,
    stop_host_calls: std::sync::atomic::AtomicUsize,
    /// Host ids removed through `RemoveStandaloneHost`, in call order.
    removed_hosts: std::sync::Mutex<Vec<String>>,
    diagnostics_entered: Option<Arc<tokio::sync::Notify>>,
    diagnostics_release: Option<Arc<tokio::sync::Notify>>,
    diagnostics_capture: Option<crate::api::DiagnosticsSnapshot>,
    history_entered: Arc<tokio::sync::Notify>,
    history_release: Arc<tokio::sync::Notify>,
    /// Number of older-history reads that reached the backend gate.
    history_calls: std::sync::atomic::AtomicUsize,
    /// Scripted history pages served in call order for attachment-refresh
    /// tests. `None` keeps the original gated stale-page fake.
    history_script: Option<
        std::sync::Mutex<
            std::collections::VecDeque<crate::api::CoreResult<crate::history::HistoryPage>>,
        >,
    >,
    /// Continuation each `load_history` call carried, in call order.
    history_continuations: std::sync::Mutex<Vec<Option<String>>>,
    /// when set, each barrier-held `load_history` call waits on its own
    /// release gate keyed by the requested continuation, and the returned page
    /// echoes that continuation in its message id/text/next cursor. Off by
    /// default so existing tests keep the original fixed stale page and gate.
    history_pages_by_continuation: bool,
    /// Release gates for `history_pages_by_continuation`, keyed by the exact
    /// requested continuation (`None` for the newest window).
    history_continuation_releases:
        std::sync::Mutex<std::collections::HashMap<Option<String>, Arc<tokio::sync::Notify>>>,
    /// Cached baseline returned by `load_cached_history`; `None` models a
    /// cold cache miss.
    cached_history: std::sync::Mutex<Option<Vec<crate::conversation::ConversationMessage>>>,
    send_entered: Arc<tokio::sync::Notify>,
    send_release: Arc<tokio::sync::Notify>,
    /// Number of admitted send futures that reached their backend gate.
    send_calls: std::sync::atomic::AtomicUsize,
    send_failure: SendFailure,
    /// Status returned by an admitted send. Defaults to `Succeeded`.
    send_status: crate::api::OnlineStatus,
    /// Whether an admitted send carries a `message_id`. `HostAccepted` with
    /// `None` models the Hub's "operation still in progress" receipt.
    send_message_id: bool,
    draft_entered: Option<Arc<tokio::sync::Notify>>,
    draft_release: Option<Arc<tokio::sync::Notify>>,
    draft_value: Option<String>,
    /// Gate one `save_draft_document` call (by zero-based call index) to model
    /// a slow encryption/SQLite flush while newer draft writes complete.
    draft_save_entered: Option<Arc<tokio::sync::Notify>>,
    draft_save_release: Option<Arc<tokio::sync::Notify>>,
    draft_save_gate_call: Option<usize>,
    draft_save_calls: std::sync::atomic::AtomicUsize,
    /// Gate `load_draft_document` while returning the disk snapshot captured
    /// at call entry; models a restore that read empty disk just before a newer
    /// SaveDraft recorded and wrote its draft.
    draft_doc_load_entered: Option<Arc<tokio::sync::Notify>>,
    draft_doc_load_release: Option<Arc<tokio::sync::Notify>>,
    draft_doc_load_gate_once: bool,
    draft_doc_load_gated: std::sync::atomic::AtomicBool,
    saved_drafts: std::sync::Mutex<std::collections::HashMap<String, String>>,
    saved_draft_docs: std::sync::Mutex<
        std::collections::HashMap<String, crate::app_state::backend::DraftDocument>,
    >,
    saved_outbox: std::sync::Mutex<Vec<crate::app_state::stores::outbox::OutboxEntry>>,
    send_records: std::sync::Mutex<std::collections::HashSet<String>>,
    recovery_entered: Option<Arc<tokio::sync::Notify>>,
    recovery_release: Option<Arc<tokio::sync::Notify>>,
    recovery_result: Option<SendFollowResult>,
    queue_entered: Option<Arc<tokio::sync::Notify>>,
    queue_release: Option<Arc<tokio::sync::Notify>>,
    queue_results: std::sync::Mutex<
        std::collections::VecDeque<crate::api::CoreResult<crate::api::PendingQueue>>,
    >,
    /// Mutable Host-truth queue for reconcile tests (BP-132). When set,
    /// `load_queue` returns this snapshot instead of `queue_results`, and
    /// `mutate_queue` applies the action to it when `queue_mutate_applies` is
    /// set before returning its scripted outcome.
    host_queue: Option<Arc<std::sync::Mutex<crate::api::PendingQueue>>>,
    queue_mutate_applies: bool,
    queue_mutate_results: std::sync::Mutex<
        std::collections::VecDeque<crate::api::CoreResult<crate::api::CommandHandle>>,
    >,
    /// Which zero-based `load_queue` call the queue barrier holds; `None`
    /// holds call 0, preserving the original single-gate behavior.
    queue_hold_call: Option<usize>,
    queue_calls: std::sync::atomic::AtomicUsize,
    /// Gates one queue mutation so a test can observe the optimistic
    /// projection while the Host round trip is still in flight.
    mutate_entered: Option<Arc<tokio::sync::Notify>>,
    mutate_release: Option<Arc<tokio::sync::Notify>>,
    mutate_calls: std::sync::atomic::AtomicUsize,
    interrupt_calls: std::sync::atomic::AtomicUsize,
    /// Session identities passed to `interrupt`, in call order.
    interrupt_sessions: std::sync::Mutex<Vec<String>>,
    interrupt_entered: Option<Arc<tokio::sync::Notify>>,
    interrupt_release: Option<Arc<tokio::sync::Notify>>,
    download_release: Arc<tokio::sync::Notify>,
    /// Optional per-call gates, consumed in order by successive downloads so a
    /// test can settle one specific in-flight download while others stay parked.
    download_gates: std::sync::Mutex<std::collections::VecDeque<Arc<tokio::sync::Notify>>>,
    attachment_cache_dir: Option<std::path::PathBuf>,
    /// Scripted persistent cache rows for attachment-cache tests. Recording a
    /// row enforces `attachment_cache_budget` (default the real 200 MiB) by
    /// evicting least-recently-used rows and deleting their files, mirroring
    /// Core's cache commit path.
    attachment_cache_records: std::sync::Mutex<Vec<crate::app_state::backend::CachedAttachment>>,
    attachment_cache_budget: Option<u64>,
    download_calls: std::sync::atomic::AtomicUsize,
    /// Scripted `download_attachment` outcomes consumed in call order. `None`
    /// keeps the original releasing fake; `Some` returns each outcome without
    /// waiting on `download_release` or `download_gates`.
    download_script: Option<
        std::sync::Mutex<
            std::collections::VecDeque<crate::api::CoreResult<crate::api::DownloadOutcome>>,
        >,
    >,
    /// Occurrence reference each `download_attachment` call was asked to fetch,
    /// in call order.
    download_references: std::sync::Mutex<Vec<String>>,
    /// Gates the first `remote_fs_capabilities` call so a test can interleave
    /// two composer updates.
    caps_entered: Option<Arc<tokio::sync::Notify>>,
    caps_release: Option<Arc<tokio::sync::Notify>>,
    caps_calls: std::sync::atomic::AtomicUsize,
    remote_fs_browse: bool,
    search_calls: std::sync::atomic::AtomicUsize,
    select_entered: Arc<tokio::sync::Notify>,
    select_release: Arc<tokio::sync::Notify>,
    create_entered: Arc<tokio::sync::Notify>,
    create_release: Arc<tokio::sync::Notify>,
    fork_entered: Arc<tokio::sync::Notify>,
    fork_release: Arc<tokio::sync::Notify>,
    read_model_entered: Option<Arc<tokio::sync::Notify>>,
    read_model_release: Option<Arc<tokio::sync::Notify>>,
    read_model_calls: std::sync::atomic::AtomicUsize,
    /// Results returned by successive `read_session_model` calls. An empty
    /// queue preserves the original `Unsupported` behavior.
    session_models: std::sync::Mutex<
        std::collections::VecDeque<crate::api::CoreResult<crate::api::SessionModel>>,
    >,
    last_session_entered: Option<Arc<tokio::sync::Notify>>,
    last_session_release: Option<Arc<tokio::sync::Notify>>,
    observe_calls: std::sync::atomic::AtomicUsize,
    /// Deliver one current `State` event and keep the observation open, so a
    /// reattached conversation settles `Live` instead of ending immediately.
    observe_live: bool,
    /// Held senders keep opted-in observations open until the backend drops.
    observe_senders: std::sync::Mutex<Vec<tokio::sync::mpsc::Sender<crate::api::SessionEvent>>>,
    /// Deliver the establishing event and then immediately close the watch,
    /// modelling a Host that keeps dropping the observation without an error.
    observe_flaps: std::sync::atomic::AtomicBool,
    /// When each observation was opened, in call order, so backoff can be
    /// asserted from arrival timing rather than only counts.
    observe_times: std::sync::Mutex<Vec<std::time::Instant>>,
    host_monitor: std::sync::Mutex<Option<HostMonitorChannels>>,
    /// Cached session rows returned without a Host call.
    cached_session_rows: Option<Vec<crate::api::SessionSummary>>,
    /// Make session-page and catalog/model reads behave like an offline Host.
    session_page_offline: bool,
    catalog_offline: bool,
    catalog_entered: Option<Arc<tokio::sync::Notify>>,
    catalog_release: Option<Arc<tokio::sync::Notify>>,
    save_catalog_entered: Option<Arc<tokio::sync::Notify>>,
    save_catalog_release: Option<Arc<tokio::sync::Notify>>,
    save_catalog_after_entered: Option<Arc<tokio::sync::Notify>>,
    save_catalog_after_release: Option<Arc<tokio::sync::Notify>>,
    /// Persisted `(host, session) -> Agent` cache mappings.
    cached_session_agents: std::sync::Mutex<std::collections::HashMap<(String, String), String>>,
    /// Whether a missing fake mapping reports `Absent` (live-like) or
    /// `Unsupported` (scenario-like memo fallback).
    cached_agent_lookup_authoritative: bool,
    /// Persisted per-Agent model catalogs.
    cached_model_catalogs:
        std::sync::Mutex<std::collections::HashMap<(String, String), crate::api::ModelCatalog>>,
    /// Persisted per-session last-known models.
    cached_session_models:
        std::sync::Mutex<std::collections::HashMap<(String, String), crate::api::SessionModel>>,
    /// Every `save_model_catalog` write, in call order.
    saved_model_catalogs: std::sync::Mutex<Vec<(String, String, crate::api::ModelCatalog)>>,
    /// Details returned by `load_session_details`; the fake models the live
    /// GetSession write-through by recording `instance_id` as the mapping.
    session_details: Option<crate::api::SessionSummary>,
    /// Per-session details for barrier tests that need more than one session.
    session_details_by_key:
        std::sync::Mutex<std::collections::HashMap<(String, String), crate::api::SessionSummary>>,
    details_entered: Option<Arc<tokio::sync::Notify>>,
    details_release: Option<Arc<tokio::sync::Notify>>,
    details_block_session: Option<String>,
    details_block_once: std::sync::atomic::AtomicBool,
    details_calls: std::sync::atomic::AtomicUsize,
    /// Number of per-Agent cached-catalog reads the controller requested.
    cached_catalog_reads: std::sync::atomic::AtomicUsize,
    /// Shell projection returned by the purely local
    /// (`ShellLoadOptions::local_only`) read Bootstrap Phase 1 performs.
    local_shell: Option<crate::app_state::backend::ShellStatus>,
    /// Hold the purely local shell read so a test can interleave a transition
    /// (forget/revoke) while Bootstrap Phase 1 is in flight.
    local_shell_entered: Option<Arc<tokio::sync::Notify>>,
    local_shell_release: Option<Arc<tokio::sync::Notify>>,
    /// `(verify_remote_account, probe_hosts)` of every `load_shell_with` call.
    shell_load_options: std::sync::Mutex<Vec<(bool, bool)>>,
    /// Host ids passed to `reset_reconnect`, in call order.
    reset_reconnect_hosts: std::sync::Mutex<Vec<String>>,
    /// Make every `reset_reconnect` fail with an `Unavailable` carrying this
    /// message.
    reset_reconnect_error: Option<&'static str>,
    /// Number of `start_host_monitor` calls.
    start_monitor_calls: std::sync::atomic::AtomicUsize,
    /// Host ids passed to each `start_host_monitor` call, in call order.
    monitored_host_ids: std::sync::Mutex<Vec<Vec<String>>>,
    /// Hold `start_host_monitor` before it resolves so a test can order the
    /// data branch's failure commit against the control branch's shell load.
    monitor_entered: Option<Arc<tokio::sync::Notify>>,
    monitor_release: Option<Arc<tokio::sync::Notify>>,
    /// Fail every `start_host_monitor` with `Revoked`.
    start_monitor_revoked: bool,
    /// `cwd` received by each session page request, in call order.
    session_page_cwds: std::sync::Mutex<Vec<Option<String>>>,
    /// Monotone timestamp for injected connection transitions.
    connection_since: std::sync::atomic::AtomicU64,
    /// Optional per-call scripted send failures; falls back to `send_failure`.
    send_failures: std::sync::Mutex<std::collections::VecDeque<SendFailure>>,
    /// Optional capabilities returned by `load_session_capabilities`.
    session_capabilities: Option<crate::api::SessionCapabilities>,
    /// Hold `load_cached_history` so a test can pause `OpenConversation`
    /// before `start_observation`.
    cached_history_entered: Option<Arc<tokio::sync::Notify>>,
    cached_history_release: Option<Arc<tokio::sync::Notify>>,
}

fn paired_host_shell(host_id: &str) -> crate::app_state::backend::ShellStatus {
    crate::app_state::backend::ShellStatus {
        paired: true,
        hosts: vec![crate::api::HostInfo {
            host_id: host_id.to_owned(),
            display_name: format!("Host {host_id}"),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    }
}

impl BarrierBackend {
    /// release gate for one barrier-held `load_history` call. Gates are
    /// created on demand so a test may release a continuation before the
    /// backend call reaches its await point (Notify stores one permit).
    fn history_continuation_gate(&self, continuation: Option<&str>) -> Arc<tokio::sync::Notify> {
        self.history_continuation_releases
            .lock()
            .expect("history continuation gates")
            .entry(continuation.map(str::to_owned))
            .or_insert_with(|| Arc::new(tokio::sync::Notify::new()))
            .clone()
    }

    /// release exactly the barrier-held older-page read whose request
    /// carried `continuation`, leaving every other continuation gated.
    fn release_history_continuation(&self, continuation: &str) {
        self.history_continuation_gate(Some(continuation))
            .notify_one();
    }

    fn take_cloud_failure(&self) -> Option<crate::api::CoreError> {
        self.cloud_failure.lock().expect("cloud failure").take()
    }

    fn new() -> Self {
        Self {
            service: crate::api::ClientService::Standalone,
            shell_entered: None,
            shell_release: None,
            shell_first: None,
            shell_after: None,
            shell_sequence: None,
            shell_calls: std::sync::atomic::AtomicUsize::new(0),
            sessions_entered: None,
            sessions_release: None,
            sessions: None,
            session_more: None,
            session_page_snapshot_required: false,
            session_page_hold_cursor: None,
            session_page_calls: std::sync::atomic::AtomicUsize::new(0),
            session_page_cursors: std::sync::Mutex::new(Vec::new()),
            session_page_completed: std::sync::atomic::AtomicUsize::new(0),
            session_page_script: std::sync::Mutex::new(std::collections::VecDeque::new()),
            session_agents_calls: std::sync::atomic::AtomicUsize::new(0),
            session_agents_entered: None,
            session_agents_release: None,
            session_agents_hold_call: None,
            session_agents_script: std::sync::Mutex::new(std::collections::VecDeque::new()),
            session_events: Arc::new(std::sync::Mutex::new(Vec::new())),
            describe_entered: None,
            describe_release: None,
            describe: None,
            cloud_dir_entered: None,
            cloud_dir_release: None,
            cloud_dir_hold_first: false,
            cloud_dir_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_dir_sequence: None,
            cloud_directory: None,
            cloud_environment: None,
            cloud_attempt: None,
            cloud_refresh_entered: None,
            cloud_refresh_release: None,
            cloud_connect_entered: None,
            cloud_connect_release: None,
            cloud_connect: None,
            cloud_connect_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_sessions_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_sessions_entered: None,
            cloud_sessions_release: None,
            cloud_sessions_hold_call: None,
            cloud_sessions_rows: std::sync::Mutex::new(Vec::new()),
            cloud_revoke_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_auth_entered: None,
            cloud_auth_release: None,
            cloud_start_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_complete_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_recover_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_auth_pending: std::sync::atomic::AtomicBool::new(false),
            cloud_complete_error: std::sync::Mutex::new(None),
            cloud_recover_error: std::sync::Mutex::new(None),
            cloud_start_error: std::sync::Mutex::new(None),
            cloud_signout_entered: None,
            cloud_signout_release: None,
            cloud_sign_out_confirmed: true,
            cloud_account: std::sync::Mutex::new(None),
            cloud_device_rows: std::sync::Mutex::new(Vec::new()),
            cloud_devices_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_devices_entered: None,
            cloud_devices_release: None,
            cloud_devices_hold_call: None,
            cloud_revoke_device_calls: std::sync::atomic::AtomicUsize::new(0),
            cloud_revoke_device_ends_session: std::sync::atomic::AtomicBool::new(false),
            cloud_revoke_device_session_ended: std::sync::atomic::AtomicBool::new(false),
            cloud_connect_revoked: false,
            cloud_connect_error: std::sync::Mutex::new(None),
            cloud_failure: std::sync::Mutex::new(None),
            forget_device_conflict: false,
            stop_host_calls: std::sync::atomic::AtomicUsize::new(0),
            removed_hosts: std::sync::Mutex::new(Vec::new()),
            diagnostics_entered: None,
            diagnostics_release: None,
            diagnostics_capture: None,
            history_entered: Arc::new(tokio::sync::Notify::new()),
            history_release: Arc::new(tokio::sync::Notify::new()),
            history_calls: std::sync::atomic::AtomicUsize::new(0),
            history_script: None,
            history_continuations: std::sync::Mutex::new(Vec::new()),
            history_pages_by_continuation: false,
            history_continuation_releases: std::sync::Mutex::new(std::collections::HashMap::new()),
            cached_history: std::sync::Mutex::new(None),
            send_entered: Arc::new(tokio::sync::Notify::new()),
            send_release: Arc::new(tokio::sync::Notify::new()),
            send_calls: std::sync::atomic::AtomicUsize::new(0),
            send_failure: SendFailure::None,
            send_status: crate::api::OnlineStatus::Succeeded,
            send_message_id: true,
            draft_entered: None,
            draft_release: None,
            draft_value: None,
            draft_save_entered: None,
            draft_save_release: None,
            draft_save_gate_call: None,
            draft_save_calls: std::sync::atomic::AtomicUsize::new(0),
            draft_doc_load_entered: None,
            draft_doc_load_release: None,
            draft_doc_load_gate_once: false,
            draft_doc_load_gated: std::sync::atomic::AtomicBool::new(false),
            saved_drafts: std::sync::Mutex::new(std::collections::HashMap::new()),
            saved_draft_docs: std::sync::Mutex::new(std::collections::HashMap::new()),
            saved_outbox: std::sync::Mutex::new(Vec::new()),
            send_records: std::sync::Mutex::new(std::collections::HashSet::new()),
            recovery_entered: None,
            recovery_release: None,
            recovery_result: None,
            queue_entered: None,
            queue_release: None,
            queue_results: std::sync::Mutex::new(std::collections::VecDeque::new()),
            host_queue: None,
            queue_mutate_applies: false,
            queue_mutate_results: std::sync::Mutex::new(std::collections::VecDeque::new()),
            queue_hold_call: None,
            queue_calls: std::sync::atomic::AtomicUsize::new(0),
            mutate_entered: None,
            mutate_release: None,
            mutate_calls: std::sync::atomic::AtomicUsize::new(0),
            interrupt_calls: std::sync::atomic::AtomicUsize::new(0),
            interrupt_sessions: std::sync::Mutex::new(Vec::new()),
            interrupt_entered: None,
            interrupt_release: None,
            download_release: Arc::new(tokio::sync::Notify::new()),
            download_gates: std::sync::Mutex::new(std::collections::VecDeque::new()),
            attachment_cache_dir: None,
            attachment_cache_records: std::sync::Mutex::new(Vec::new()),
            attachment_cache_budget: None,
            download_calls: std::sync::atomic::AtomicUsize::new(0),
            download_script: None,
            download_references: std::sync::Mutex::new(Vec::new()),
            caps_entered: None,
            caps_release: None,
            caps_calls: std::sync::atomic::AtomicUsize::new(0),
            remote_fs_browse: false,
            search_calls: std::sync::atomic::AtomicUsize::new(0),
            select_entered: Arc::new(tokio::sync::Notify::new()),
            select_release: Arc::new(tokio::sync::Notify::new()),
            create_entered: Arc::new(tokio::sync::Notify::new()),
            create_release: Arc::new(tokio::sync::Notify::new()),
            fork_entered: Arc::new(tokio::sync::Notify::new()),
            fork_release: Arc::new(tokio::sync::Notify::new()),
            read_model_entered: None,
            read_model_release: None,
            read_model_calls: std::sync::atomic::AtomicUsize::new(0),
            session_models: std::sync::Mutex::new(std::collections::VecDeque::new()),
            last_session_entered: None,
            last_session_release: None,
            observe_calls: std::sync::atomic::AtomicUsize::new(0),
            observe_live: false,
            observe_senders: std::sync::Mutex::new(Vec::new()),
            observe_flaps: std::sync::atomic::AtomicBool::new(false),
            observe_times: std::sync::Mutex::new(Vec::new()),
            host_monitor: std::sync::Mutex::new(None),
            cached_session_rows: None,
            session_page_offline: false,
            catalog_offline: false,
            catalog_entered: None,
            catalog_release: None,
            save_catalog_entered: None,
            save_catalog_release: None,
            save_catalog_after_entered: None,
            save_catalog_after_release: None,
            cached_session_agents: std::sync::Mutex::new(std::collections::HashMap::new()),
            cached_agent_lookup_authoritative: false,
            cached_model_catalogs: std::sync::Mutex::new(std::collections::HashMap::new()),
            cached_session_models: std::sync::Mutex::new(std::collections::HashMap::new()),
            saved_model_catalogs: std::sync::Mutex::new(Vec::new()),
            session_details: None,
            session_details_by_key: std::sync::Mutex::new(std::collections::HashMap::new()),
            details_entered: None,
            details_release: None,
            details_block_session: None,
            details_block_once: std::sync::atomic::AtomicBool::new(false),
            details_calls: std::sync::atomic::AtomicUsize::new(0),
            cached_catalog_reads: std::sync::atomic::AtomicUsize::new(0),
            local_shell: None,
            local_shell_entered: None,
            local_shell_release: None,
            shell_load_options: std::sync::Mutex::new(Vec::new()),
            reset_reconnect_hosts: std::sync::Mutex::new(Vec::new()),
            reset_reconnect_error: None,
            start_monitor_calls: std::sync::atomic::AtomicUsize::new(0),
            monitored_host_ids: std::sync::Mutex::new(Vec::new()),
            monitor_entered: None,
            monitor_release: None,
            start_monitor_revoked: false,
            session_page_cwds: std::sync::Mutex::new(Vec::new()),
            connection_since: std::sync::atomic::AtomicU64::new(0),
            send_failures: std::sync::Mutex::new(std::collections::VecDeque::new()),
            session_capabilities: None,
            cached_history_entered: None,
            cached_history_release: None,
        }
    }

    /// Inject one `HostCatalogChanged` hint for the running monitor.
    fn push_catalog_change(&self, host_id: &str, version: u64) {
        let sender = self
            .host_monitor
            .lock()
            .expect("host monitor channels")
            .as_ref()
            .expect("Host monitor is not running")
            .catalog
            .clone();
        sender
            .try_send((host_id.to_owned(), version))
            .expect("catalog injection queue");
    }

    /// Inject one connection transition for the running monitor.
    fn push_connection_state(&self, host_id: &str, state: crate::api::ConnectionState) {
        self.push_connection(host_id, state, None);
    }

    /// Inject one connection transition carrying a terminal code.
    fn push_connection_code(
        &self,
        host_id: &str,
        state: crate::api::ConnectionState,
        code: Option<&str>,
    ) {
        self.push_connection(host_id, state, code);
    }

    fn push_connection(
        &self,
        host_id: &str,
        state: crate::api::ConnectionState,
        code: Option<&str>,
    ) {
        let sender = self
            .host_monitor
            .lock()
            .expect("host monitor channels")
            .as_ref()
            .expect("Host monitor is not running")
            .connections
            .clone();
        sender
            .try_send(crate::api::ConnectionSnapshot {
                host_id: host_id.to_owned(),
                state,
                code: code.map(str::to_owned),
                since_unix_ms: self
                    .connection_since
                    .fetch_add(1, std::sync::atomic::Ordering::SeqCst),
            })
            .expect("connection injection queue");
    }

    /// End every open observation stream, like a Host dropping the watch.
    fn end_observations(&self) {
        self.observe_senders
            .lock()
            .expect("observe senders")
            .clear();
    }
}

impl CoreBackend for BarrierBackend {
    fn service(&self) -> crate::api::ClientService {
        self.service
    }

    fn load_shell(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::ShellStatus>,
    > {
        self.load_shell_with(crate::app_state::backend::ShellLoadOptions::authoritative())
    }

    fn load_shell_with(
        &self,
        options: crate::app_state::backend::ShellLoadOptions,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::ShellStatus>,
    > {
        self.shell_load_options
            .lock()
            .expect("shell load options")
            .push((options.verify_remote_account, options.probe_hosts));
        if !options.verify_remote_account && !options.probe_hosts {
            // The purely local read never reaches the network barrier: Bootstrap
            // publishes it before any network await. A test may still hold it to
            // interleave a transition while Phase 1 is in flight.
            let status = self.local_shell.clone().unwrap_or_default();
            let entered = self.local_shell_entered.clone();
            let release = self.local_shell_release.clone();
            return Box::pin(async move {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
                Ok(status)
            });
        }
        let call = self
            .shell_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if call == 0 {
                if let (Some(entered), Some(release)) = (&self.shell_entered, &self.shell_release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            if let Some(sequence) = &self.shell_sequence {
                if let Some(status) = sequence.lock().expect("shell sequence").pop_front() {
                    return Ok(status);
                }
            }
            let status = if call == 0 {
                self.shell_first.clone().unwrap_or_default()
            } else {
                self.shell_after.clone().unwrap_or_default()
            };
            Ok(status)
        })
    }

    fn reset_reconnect(
        &self,
        host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        self.reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .push(host_id.to_owned());
        let failure = self.reset_reconnect_error;
        Box::pin(async move {
            match failure {
                Some(message) => Err(crate::api::CoreError::Unavailable(message.into())),
                None => Ok(()),
            }
        })
    }
    fn forget_device(
        &self,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        if self.forget_device_conflict {
            return Box::pin(async {
                Err(crate::api::CoreError::Conflict(
                    "revoke the active pairing before forgetting this device".into(),
                ))
            });
        }
        Box::pin(async { Ok(()) })
    }
    fn remove_standalone_host(
        &self,
        host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let host_id = host_id.to_owned();
        if !self
            .shell_first
            .as_ref()
            .is_some_and(|status| status.hosts.iter().any(|host| host.host_id == host_id))
        {
            return Box::pin(async {
                Err(crate::api::CoreError::NotFound("standalone Host".into()))
            });
        }
        self.removed_hosts
            .lock()
            .expect("removed hosts")
            .push(host_id);
        Box::pin(async { Ok(()) })
    }
    fn connect_host(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::api::ConnectionSnapshot>,
    > {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn disconnect_host(&self, _host_id: &str) {}

    fn start_host_monitor(
        &self,
        host_ids: Vec<String>,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::HostMonitorSubscription>,
    > {
        self.start_monitor_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.monitored_host_ids
            .lock()
            .expect("monitored host ids")
            .push(host_ids);
        let (connections, changes) = tokio::sync::mpsc::channel(16);
        let (catalog, catalog_changes) = tokio::sync::mpsc::channel(16);
        *self.host_monitor.lock().expect("host monitor channels") = Some(HostMonitorChannels {
            connections,
            catalog,
        });
        let revoked = self.start_monitor_revoked;
        let entered = self.monitor_entered.clone();
        let release = self.monitor_release.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            if revoked {
                return Err(crate::api::CoreError::Revoked);
            }
            Ok(crate::app_state::backend::HostMonitorSubscription {
                changes,
                catalog_changes: Some(catalog_changes),
            })
        })
    }

    fn load_session_page(
        &self,
        _request: &crate::api::SessionListRequest,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::SessionList>>
    {
        self.session_page_cursors
            .lock()
            .expect("session page cursors")
            .push(_request.cursor.clone());
        self.session_page_cwds
            .lock()
            .expect("session page cwds")
            .push(_request.cwd.clone());
        let scripted = self
            .session_page_script
            .lock()
            .expect("session page script")
            .pop_front();
        let list = scripted.or_else(|| {
            if _request.cursor.is_some() {
                self.session_more.clone().or_else(|| self.sessions.clone())
            } else {
                self.sessions.clone()
            }
        });
        let offline = self.session_page_offline;
        let page_error =
            (self.session_page_snapshot_required && _request.cursor.is_some()).then(|| {
                crate::api::CoreError::Api {
                    code: Some(whalerein_proto::ErrorCode::SnapshotRequired),
                    message: "page cursor is stale".into(),
                }
            });
        let hold = self
            .session_page_hold_cursor
            .as_deref()
            .is_none_or(|cursor| _request.cursor.as_deref() == Some(cursor));
        let call = self
            .session_page_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.session_events
            .lock()
            .expect("session events")
            .push(format!("page_start:{call}"));
        let events = Arc::clone(&self.session_events);
        Box::pin(async move {
            let outcome = async {
                if offline {
                    return Err(crate::api::CoreError::HostOffline);
                }
                if hold {
                    if let (Some(entered), Some(release)) =
                        (&self.sessions_entered, &self.sessions_release)
                    {
                        entered.notify_one();
                        release.notified().await;
                    }
                }
                if let Some(error) = page_error {
                    return Err(error);
                }
                list.map(Ok)
                    .unwrap_or_else(|| Err(crate::api::CoreError::Unsupported))
            }
            .await;
            self.session_page_completed
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            events
                .lock()
                .expect("session events")
                .push(format!("page_done:{call}"));
            outcome
        })
    }
    fn load_session_agents(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Vec<crate::api::SourceInstance>>,
    > {
        let call = self
            .session_agents_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.session_events
            .lock()
            .expect("session events")
            .push(format!("agents_start:{call}"));
        let hold = self.session_agents_hold_call == Some(call);
        let entered = self.session_agents_entered.clone();
        let release = self.session_agents_release.clone();
        let outcome = self
            .session_agents_script
            .lock()
            .expect("session agents script")
            .pop_front()
            .unwrap_or_else(|| Ok(Vec::new()));
        let events = Arc::clone(&self.session_events);
        Box::pin(async move {
            if hold {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            events
                .lock()
                .expect("session events")
                .push(format!("agents_done:{call}"));
            outcome
        })
    }
    fn cached_sessions(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Vec<crate::api::SessionSummary>>,
    > {
        let rows = self.cached_session_rows.clone().unwrap_or_default();
        Box::pin(async move { Ok(rows) })
    }
    fn cached_session_agent(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::CachedAgentLookup>,
    > {
        let agent = self
            .cached_session_agents
            .lock()
            .expect("cached session agents")
            .get(&(host_id.to_owned(), session_id.to_owned()))
            .cloned();
        let authoritative = self.cached_agent_lookup_authoritative;
        Box::pin(async move {
            Ok(match agent {
                Some(agent) if !agent.is_empty() => {
                    crate::app_state::backend::CachedAgentLookup::Found(agent)
                }
                _ if authoritative => crate::app_state::backend::CachedAgentLookup::Absent,
                _ => crate::app_state::backend::CachedAgentLookup::Unsupported,
            })
        })
    }
    fn stop_host_monitor(
        &self,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        self.stop_host_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        *self.host_monitor.lock().expect("host monitor channels") = None;
        Box::pin(async { Ok(()) })
    }
    fn describe_attachment(
        &self,
        _key: &crate::api::SessionKey,
        _reference: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::AttachmentDescriptor>,
    > {
        let entered = self.describe_entered.clone();
        let release = self.describe_release.clone();
        let descriptor = self.describe.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            descriptor.ok_or(crate::api::CoreError::Unsupported)
        })
    }
    fn cloud_auth_complete(
        &self,
        _callback_url: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::snapshot::CloudAccountProfile>,
    > {
        self.cloud_complete_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entered = self.cloud_auth_entered.clone();
        let release = self.cloud_auth_release.clone();
        let error = *self.cloud_complete_error.lock().expect("complete error");
        let account = self.cloud_account.lock().expect("cloud account").clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            if let Some(make_err) = error {
                let error = make_err();
                if matches!(
                    error,
                    crate::api::CoreError::Unauthorized
                        | crate::api::CoreError::AuthenticationRequired
                        | crate::api::CoreError::ProtocolIncompatible
                        | crate::api::CoreError::Revoked
                ) {
                    self.cloud_auth_pending
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                return Err(error);
            }
            match account {
                Some(account) => {
                    self.cloud_auth_pending
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    Ok(account)
                }
                None => Err(crate::api::CoreError::Unsupported),
            }
        })
    }
    fn cloud_auth_has_pending_attempt(
        &self,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<bool>> {
        let pending = self
            .cloud_auth_pending
            .load(std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move { Ok(pending) })
    }
    fn cloud_auth_recover(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::snapshot::CloudAccountProfile>,
    > {
        self.cloud_recover_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let error = *self.cloud_recover_error.lock().expect("recover error");
        let account = self.cloud_account.lock().expect("cloud account").clone();
        Box::pin(async move {
            if let Some(make_err) = error {
                let error = make_err();
                if matches!(
                    error,
                    crate::api::CoreError::Unauthorized
                        | crate::api::CoreError::AuthenticationRequired
                        | crate::api::CoreError::ProtocolIncompatible
                        | crate::api::CoreError::Revoked
                ) {
                    self.cloud_auth_pending
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                }
                return Err(error);
            }
            match account {
                Some(account) => {
                    self.cloud_auth_pending
                        .store(false, std::sync::atomic::Ordering::SeqCst);
                    Ok(account)
                }
                None => Err(crate::api::CoreError::Unsupported),
            }
        })
    }
    fn cloud_environment(&self) -> Option<String> {
        self.cloud_environment.clone()
    }
    fn cloud_auth_start(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::snapshot::CloudAuthAttemptInfo>,
    > {
        self.cloud_start_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let error = *self.cloud_start_error.lock().expect("start error");
        let attempt = self.cloud_attempt.clone();
        Box::pin(async move {
            if let Some(make_err) = error {
                return Err(make_err());
            }
            let attempt = attempt.ok_or(crate::api::CoreError::Unsupported)?;
            self.cloud_auth_pending
                .store(true, std::sync::atomic::Ordering::SeqCst);
            Ok(attempt)
        })
    }
    fn cloud_sign_out(
        &self,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<bool>> {
        let entered = self.cloud_signout_entered.clone();
        let release = self.cloud_signout_release.clone();
        let confirmed = self.cloud_sign_out_confirmed;
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(confirmed)
        })
    }
    fn refresh_cloud_account(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::snapshot::CloudAccountProfile>,
    > {
        let entered = self.cloud_refresh_entered.clone();
        let release = self.cloud_refresh_release.clone();
        let account = self.cloud_account.lock().expect("cloud account").clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            account.ok_or(crate::api::CoreError::Unsupported)
        })
    }
    fn connect_cloud(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::snapshot::CloudConnectOutcome>,
    > {
        self.cloud_connect_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(error) = self
            .cloud_connect_error
            .lock()
            .expect("cloud connect error")
            .take()
        {
            return Box::pin(async move { Err(error) });
        }
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        if self.cloud_connect_revoked {
            return Box::pin(async { Err(crate::api::CoreError::Revoked) });
        }
        let entered = self.cloud_connect_entered.clone();
        let release = self.cloud_connect_release.clone();
        let outcome = self.cloud_connect.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            outcome.ok_or(crate::api::CoreError::Unsupported)
        })
    }
    fn cloud_account_sessions(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Vec<crate::app_state::snapshot::CloudAccountSessionInfo>>,
    > {
        let call = self
            .cloud_sessions_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let failure = self.take_cloud_failure();
        let rows = self
            .cloud_sessions_rows
            .lock()
            .expect("cloud session rows")
            .clone();
        let hold = self.cloud_sessions_hold_call == Some(call);
        let entered = self.cloud_sessions_entered.clone();
        let release = self.cloud_sessions_release.clone();
        Box::pin(async move {
            if hold {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            Ok(rows)
        })
    }
    fn cloud_revoke_session(
        &self,
        _session_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<String>> {
        self.cloud_revoke_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    fn cloud_revoke_all_sessions(
        &self,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<String>> {
        self.cloud_revoke_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    fn cloud_directory(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Vec<crate::app_state::snapshot::CloudDirectoryHostEntry>>,
    > {
        let entered = self.cloud_dir_entered.clone();
        let release = self.cloud_dir_release.clone();
        let directory = self.cloud_directory.clone();
        let call = self
            .cloud_dir_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let hold = if self.cloud_dir_hold_first {
            call == 0
        } else {
            entered.is_some() && release.is_some()
        };
        let sequenced = self
            .cloud_dir_sequence
            .as_ref()
            .and_then(|results| results.lock().expect("cloud directory results").pop_front());
        let failure = self.take_cloud_failure();
        Box::pin(async move {
            if hold {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if let Some(result) = sequenced {
                return result;
            }
            directory.ok_or(crate::api::CoreError::Unsupported)
        })
    }
    fn cloud_devices(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<(
            Vec<crate::app_state::snapshot::CloudClientDeviceInfo>,
            u32,
            u32,
        )>,
    > {
        let call = self
            .cloud_devices_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let failure = self.take_cloud_failure();
        let ended = self
            .cloud_revoke_device_session_ended
            .load(std::sync::atomic::Ordering::SeqCst);
        let rows = self
            .cloud_device_rows
            .lock()
            .expect("cloud device rows")
            .clone();
        let hold = self.cloud_devices_hold_call == Some(call);
        let entered = self.cloud_devices_entered.clone();
        let release = self.cloud_devices_release.clone();
        Box::pin(async move {
            if hold {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            if let Some(error) = failure {
                return Err(error);
            }
            if ended {
                return Err(crate::api::CoreError::AuthenticationRequired);
            }
            let active = rows.iter().filter(|row| row.state == "active").count() as u32;
            Ok((rows, 5, active))
        })
    }
    fn revoke_cloud_device(
        &self,
        client_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<String>> {
        self.cloud_revoke_device_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        let was_current = {
            let mut rows = self.cloud_device_rows.lock().expect("cloud device rows");
            let was_current = rows
                .iter()
                .any(|row| row.client_id == client_id && row.is_current);
            rows.retain(|row| row.client_id != client_id);
            was_current
        };
        if was_current
            || self
                .cloud_revoke_device_ends_session
                .load(std::sync::atomic::Ordering::SeqCst)
        {
            self.cloud_revoke_device_session_ended
                .store(true, std::sync::atomic::Ordering::SeqCst);
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    fn remove_cloud_host(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<String>> {
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok("removing".to_owned()) })
    }
    fn revoke_cloud_host(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<String>> {
        if let Some(error) = self.take_cloud_failure() {
            return Box::pin(async move { Err(error) });
        }
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    fn load_session_capabilities(
        &self,
        _key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<crate::api::SessionCapabilities>>,
    > {
        let entered = self.last_session_entered.clone();
        let release = self.last_session_release.clone();
        let capabilities = self.session_capabilities.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(capabilities)
        })
    }
    fn load_session_details(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::SessionSummary>>
    {
        let host_id = key.host_id.clone();
        let session_id = key.session_id.clone();
        let details = self
            .session_details_by_key
            .lock()
            .expect("session details")
            .get(&(host_id.clone(), session_id.clone()))
            .cloned()
            .or_else(|| self.session_details.clone());
        let entered = self.details_entered.clone();
        let release = self.details_release.clone();
        let block_session = self.details_block_session.clone();
        let block_once = self
            .details_block_once
            .swap(false, std::sync::atomic::Ordering::SeqCst);
        self.details_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            if block_once
                && block_session
                    .as_deref()
                    .is_none_or(|blocked| blocked == session_id)
            {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            let details = details.ok_or(crate::api::CoreError::Unsupported)?;
            // Model the live GetSession write-through: a successful details
            // read materializes the readable session→Agent mapping.
            if !details.instance_id.is_empty() {
                self.cached_session_agents
                    .lock()
                    .expect("cached session agents")
                    .insert((host_id, session_id), details.instance_id.clone());
            }
            Ok(details)
        })
    }
    fn load_model_catalog(
        &self,
        _key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::ModelCatalog>>
    {
        let offline = self.catalog_offline;
        let entered = self.catalog_entered.clone();
        let release = self.catalog_release.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            if offline {
                return Err(crate::api::CoreError::HostOffline);
            }
            Ok(crate::api::ModelCatalog {
                default_selection: Some(crate::api::ModelChoice {
                    provider: "openai".into(),
                    model: "gpt".into(),
                    effort: Some("high".into()),
                }),
                groups: vec![crate::api::ModelProvider {
                    id: "openai".into(),
                    name: "OpenAI".into(),
                    models: vec![crate::api::ModelEntry {
                        id: "gpt".into(),
                        name: "GPT".into(),
                        efforts: vec![crate::api::ModelEffort {
                            id: "high".into(),
                            name: "High".into(),
                        }],
                        default_effort: "high".into(),
                    }],
                }],
                failures: vec![],
                effect_scope: "session".into(),
                complete: true,
            })
        })
    }
    fn cached_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<crate::api::ModelCatalog>>,
    > {
        self.cached_catalog_reads
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let catalog = self
            .cached_model_catalogs
            .lock()
            .expect("cached model catalogs")
            .get(&(host_id.to_owned(), agent_id.to_owned()))
            .cloned();
        Box::pin(async move { Ok(catalog) })
    }
    fn save_model_catalog(
        &self,
        host_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let key = (host_id.to_owned(), agent_id.to_owned());
        self.cached_model_catalogs
            .lock()
            .expect("cached model catalogs")
            .insert(key, catalog.clone());
        self.saved_model_catalogs
            .lock()
            .expect("saved model catalogs")
            .push((host_id.to_owned(), agent_id.to_owned(), catalog.clone()));
        Box::pin(async { Ok(()) })
    }
    fn save_model_catalog_for_session(
        &self,
        host_id: &str,
        session_id: &str,
        agent_id: &str,
        catalog: &crate::api::ModelCatalog,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<bool>> {
        let entered = self.save_catalog_entered.clone();
        let release = self.save_catalog_release.clone();
        let after_entered = self.save_catalog_after_entered.clone();
        let after_release = self.save_catalog_after_release.clone();
        let host_id = host_id.to_owned();
        let session_id = session_id.to_owned();
        let agent_id = agent_id.to_owned();
        let catalog = catalog.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            let current = self
                .cached_session_agents
                .lock()
                .expect("cached session agents")
                .get(&(host_id.clone(), session_id.clone()))
                .cloned();
            if current.as_deref() != Some(agent_id.as_str()) {
                return Ok(false);
            }
            self.cached_model_catalogs
                .lock()
                .expect("cached model catalogs")
                .insert((host_id.clone(), agent_id.clone()), catalog.clone());
            self.saved_model_catalogs
                .lock()
                .expect("saved model catalogs")
                .push((host_id, agent_id, catalog));
            if let (Some(entered), Some(release)) = (after_entered, after_release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(true)
        })
    }
    fn read_session_model(
        &self,
        _key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::SessionModel>>
    {
        let call = self
            .read_model_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entered = self.read_model_entered.clone();
        let release = self.read_model_release.clone();
        let offline = self.catalog_offline;
        let result = self
            .session_models
            .lock()
            .expect("session models")
            .pop_front()
            .unwrap_or(Err(crate::api::CoreError::Unsupported));
        Box::pin(async move {
            if offline {
                return Err(crate::api::CoreError::HostOffline);
            }
            // Hold only the first read so a test can order an in-flight passive
            // read against the selection's read-back.
            if call == 0 {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            result
        })
    }
    fn cached_session_model(
        &self,
        host_id: &str,
        session_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<crate::api::SessionModel>>,
    > {
        let model = self
            .cached_session_models
            .lock()
            .expect("cached session models")
            .get(&(host_id.to_owned(), session_id.to_owned()))
            .cloned();
        Box::pin(async move { Ok(model) })
    }
    fn save_session_model(
        &self,
        host_id: &str,
        session_id: &str,
        model: &crate::api::SessionModel,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        self.cached_session_models
            .lock()
            .expect("cached session models")
            .insert((host_id.to_owned(), session_id.to_owned()), model.clone());
        Box::pin(async { Ok(()) })
    }
    fn select_session_model(
        &self,
        key: &crate::api::SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        let entered = Arc::clone(&self.select_entered);
        let release = Arc::clone(&self.select_release);
        let session_id = key.session_id.clone();
        let choice = crate::api::ModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        };
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(crate::api::CommandHandle {
                request_id: format!("req-select-{session_id}"),
                command_id: format!("cmd-select-{session_id}"),
                status: crate::api::OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: Some(crate::api::ModelSelectionReceipt {
                    selected: Some(choice),
                    effect_scope: "session".into(),
                    default_persistence: "persisted".into(),
                }),
                lifecycle_receipt: None,
                question_receipt: None,
            })
        })
    }
    fn create_session(
        &self,
        host_id: &str,
        _input: crate::api::CreateSessionInput,
        _instance_id: Option<&str>,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        let entered = Arc::clone(&self.create_entered);
        let release = Arc::clone(&self.create_release);
        let host_id = host_id.to_owned();
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(crate::api::CommandHandle {
                request_id: format!("req-create-{host_id}"),
                command_id: format!("cmd-create-{host_id}"),
                status: crate::api::OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: Some(crate::api::LifecycleReceipt {
                    session_id: format!("created-on-{host_id}"),
                    parent_session_id: None,
                    operation: "create".into(),
                    disposition: "READY".into(),
                    warning_code: None,
                    operation_id: None,
                    phase: None,
                    reason_code: None,
                    retryable: false,
                    reconcile_mode: None,
                    reconcile_key: None,
                    warning_detail: None,
                    session: None,
                }),
                question_receipt: None,
            })
        })
    }
    fn fork_session(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::ForkOutcome>>
    {
        let entered = Arc::clone(&self.fork_entered);
        let release = Arc::clone(&self.fork_release);
        let parent = key.session_id.clone();
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            Ok(crate::api::ForkOutcome {
                handle: crate::api::CommandHandle {
                    request_id: format!("req-fork-{parent}"),
                    command_id: format!("cmd-fork-{parent}"),
                    status: crate::api::OnlineStatus::Succeeded,
                    message_id: None,
                    delivery_id: None,
                    model_selection: None,
                    lifecycle_receipt: Some(crate::api::LifecycleReceipt {
                        session_id: format!("child-of-{parent}"),
                        parent_session_id: Some(parent),
                        operation: "fork".into(),
                        disposition: "READY".into(),
                        warning_code: None,
                        operation_id: None,
                        phase: None,
                        reason_code: None,
                        retryable: false,
                        reconcile_mode: None,
                        reconcile_key: None,
                        warning_detail: None,
                        session: None,
                    }),
                    question_receipt: None,
                },
                working_directory: Some("/work".into()),
                working_directory_error: None,
            })
        })
    }
    fn load_cached_history(
        &self,
        _key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<Vec<crate::conversation::ConversationMessage>>>,
    > {
        let value = self.cached_history.lock().expect("cached history").clone();
        let entered = self.cached_history_entered.clone();
        let release = self.cached_history_release.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(value)
        })
    }
    fn load_history(
        &self,
        session: &crate::api::SessionKey,
        continuation: Option<String>,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::history::HistoryPage>>
    {
        if let Some(script) = &self.history_script {
            self.history_calls
                .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
            self.history_continuations
                .lock()
                .expect("history continuations")
                .push(continuation);
            let next = script.lock().expect("history script").pop_front();
            return Box::pin(async move {
                next.unwrap_or_else(|| {
                    Err(crate::api::CoreError::Internal(
                        "history script exhausted".into(),
                    ))
                })
            });
        }
        let session = session.clone();
        let entered = Arc::clone(&self.history_entered);
        let distinct_pages = self.history_pages_by_continuation;
        let release = if distinct_pages {
            // each request's response is gated and shaped by its own
            // requested continuation, so a stale page and the replacement
            // window's page are observably different and can be released in a
            // deterministic order.
            self.history_continuation_gate(continuation.as_deref())
        } else {
            Arc::clone(&self.history_release)
        };
        let label = continuation.unwrap_or_else(|| "latest".to_owned());
        self.history_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            let (message_id, text, cursor) = if distinct_pages {
                (
                    format!("{}-old-{label}", session.session_id),
                    format!("history page requested with continuation {label}"),
                    format!("next-{label}"),
                )
            } else {
                (
                    format!("{}-old", session.session_id),
                    "stale history".to_owned(),
                    "stale-cursor".to_owned(),
                )
            };
            Ok(crate::history::HistoryPage {
                projection: "proj".into(),
                messages: vec![crate::conversation::ConversationMessage {
                    message_id,
                    role: crate::conversation::MessageRole::Assistant,
                    blocks: vec![crate::conversation::ContentBlock {
                        block_id: "b1".into(),
                        content: Some(crate::conversation::content_block::Content::Text(
                            crate::conversation::content_block::TextContent { text },
                        )),
                    }],
                    authored_at_unix_ms: 1,
                    delivery_id: None,
                }],
                activities: Vec::new(),
                continuation: Some(cursor.parse().expect("continuation")),
                complete: false,
                source: crate::history::HistorySource::Online,
            })
        })
    }
    fn load_draft(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<Option<String>>> {
        let entered = self.draft_entered.clone();
        let release = self.draft_release.clone();
        let value = self.draft_value.clone();
        let key = key.clone();
        let saved = self
            .saved_drafts
            .lock()
            .expect("saved drafts")
            .get(&format!("{}/{}", key.host_id, key.session_id))
            .cloned();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(value.or(saved))
        })
    }
    fn save_draft(
        &self,
        key: &crate::api::SessionKey,
        text: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let key = format!("{}/{}", key.host_id, key.session_id);
        if text.is_empty() {
            self.saved_drafts.lock().expect("saved drafts").remove(&key);
        } else {
            self.saved_drafts
                .lock()
                .expect("saved drafts")
                .insert(key, text.to_owned());
        }
        Box::pin(async { Ok(()) })
    }
    fn clear_draft(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let composite = format!("{}/{}", key.host_id, key.session_id);
        self.saved_drafts
            .lock()
            .expect("saved drafts")
            .remove(&composite);
        self.saved_draft_docs
            .lock()
            .expect("saved draft docs")
            .remove(&composite);
        Box::pin(async { Ok(()) })
    }
    fn load_draft_document(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<crate::app_state::backend::DraftDocument>>,
    > {
        let composite = format!("{}/{}", key.host_id, key.session_id);
        if let (Some(entered), Some(release)) = (
            self.draft_doc_load_entered.clone(),
            self.draft_doc_load_release.clone(),
        ) {
            if self.draft_doc_load_gate_once
                && self
                    .draft_doc_load_gated
                    .swap(true, std::sync::atomic::Ordering::SeqCst)
            {
                // One-shot gate already consumed: later reads are immediate.
            } else {
                // Snapshot both rows at entry, then hold the result until released:
                // a newer save may land while this read is in flight.
                let existing_doc = self
                    .saved_draft_docs
                    .lock()
                    .expect("saved draft docs")
                    .get(&composite)
                    .cloned();
                let saved_text = self
                    .saved_drafts
                    .lock()
                    .expect("saved drafts")
                    .get(&composite)
                    .cloned();
                return Box::pin(async move {
                    entered.notify_one();
                    release.notified().await;
                    if let Some(doc) = existing_doc {
                        return Ok(Some(doc));
                    }
                    Ok(
                        saved_text.map(|text| crate::app_state::backend::DraftDocument {
                            text,
                            ..crate::app_state::backend::DraftDocument::default()
                        }),
                    )
                });
            }
        }
        if let Some(doc) = self
            .saved_draft_docs
            .lock()
            .expect("saved draft docs")
            .get(&composite)
            .cloned()
        {
            return Box::pin(async move { Ok(Some(doc)) });
        }
        let key = key.clone();
        Box::pin(async move {
            Ok(self
                .load_draft(&key)
                .await?
                .map(|text| crate::app_state::backend::DraftDocument {
                    text,
                    ..crate::app_state::backend::DraftDocument::default()
                }))
        })
    }
    fn save_draft_document(
        &self,
        key: &crate::api::SessionKey,
        document: &crate::app_state::backend::DraftDocument,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let call = self
            .draft_save_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entered = self.draft_save_entered.clone();
        let release = self.draft_save_release.clone();
        let gated = self.draft_save_gate_call.is_none_or(|index| index == call);
        let composite = format!("{}/{}", key.host_id, key.session_id);
        let document = document.clone();
        Box::pin(async move {
            if gated {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            if document.is_empty() {
                self.saved_draft_docs
                    .lock()
                    .expect("saved draft docs")
                    .remove(&composite);
                self.saved_drafts
                    .lock()
                    .expect("saved drafts")
                    .remove(&composite);
            } else {
                self.saved_draft_docs
                    .lock()
                    .expect("saved draft docs")
                    .insert(composite.clone(), document.clone());
                if document.text.is_empty() {
                    self.saved_drafts
                        .lock()
                        .expect("saved drafts")
                        .remove(&composite);
                } else {
                    self.saved_drafts
                        .lock()
                        .expect("saved drafts")
                        .insert(composite, document.text.clone());
                }
            }
            Ok(())
        })
    }
    fn recover_retained_send(
        &self,
        operation_id: &str,
        _follow: bool,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Option<crate::app_state::backend::SendFollowResult>>,
    > {
        let entered = self.recovery_entered.clone();
        let release = self.recovery_release.clone();
        // A fixture may leave the operation identity empty so the recovery
        // result binds to the identity the controller actually recorded.
        let mut result = self.recovery_result.clone();
        if let Some(result) = result.as_mut() {
            if result.operation_id.is_empty() {
                result.operation_id = operation_id.to_owned();
            }
        }
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(result)
        })
    }
    fn send_message_with_attachments(
        &self,
        _operation_id: &str,
        key: &crate::api::SessionKey,
        text: &str,
        delivery: crate::api::DeliveryMode,
        _attachments: &crate::app_state::backend::SendAttachments,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        self.send_message(key, text, delivery)
    }
    fn save_outbox_entry(
        &self,
        entry: &crate::app_state::stores::outbox::OutboxEntry,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        let mut guard = self.saved_outbox.lock().expect("saved outbox");
        if let Some(existing) = guard.iter_mut().find(|e| e.client_id == entry.client_id) {
            *existing = entry.clone();
        } else {
            guard.push(entry.clone());
        }
        Box::pin(async { Ok(()) })
    }
    fn delete_outbox_entry(
        &self,
        client_id: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        self.saved_outbox
            .lock()
            .expect("saved outbox")
            .retain(|entry| entry.client_id != client_id);
        Box::pin(async { Ok(()) })
    }
    fn load_outbox_entries(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<Vec<crate::app_state::stores::outbox::OutboxEntry>>,
    > {
        let entries = self.saved_outbox.lock().expect("saved outbox").clone();
        Box::pin(async move { Ok(entries) })
    }
    fn has_send_record(&self, operation_id: &str) -> bool {
        self.send_records
            .lock()
            .expect("send records")
            .contains(operation_id)
    }
    fn send_message(
        &self,
        session: &crate::api::SessionKey,
        _text: &str,
        _mode: crate::api::DeliveryMode,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        self.send_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let session = session.clone();
        let entered = Arc::clone(&self.send_entered);
        let release = Arc::clone(&self.send_release);
        let failure = self
            .send_failures
            .lock()
            .expect("send failures")
            .pop_front()
            .unwrap_or(self.send_failure);
        let status = self.send_status;
        let include_message_id = self.send_message_id;
        Box::pin(async move {
            entered.notify_one();
            release.notified().await;
            match failure {
                SendFailure::None => {}
                SendFailure::Error => {
                    return Err(crate::api::CoreError::Unavailable(
                        "send command lane failed".into(),
                    ));
                }
                SendFailure::Timeout => return Err(crate::api::CoreError::Timeout),
                SendFailure::Quota => {
                    return Err(crate::api::CoreError::QuotaExhausted {
                        meter: None,
                        reset_at: None,
                        retry_after_ms: Some(1_000),
                    });
                }
                SendFailure::HostRejected => return Err(crate::api::CoreError::HostRejected),
                SendFailure::AuthenticationRequired => {
                    return Err(crate::api::CoreError::AuthenticationRequired);
                }
            }
            Ok(crate::api::CommandHandle {
                command_id: format!("cmd-{}", session.session_id),
                request_id: format!("req-{}", session.session_id),
                status,
                message_id: include_message_id.then(|| format!("msg-{}", session.session_id)),
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            })
        })
    }
    fn load_queue(
        &self,
        _key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::PendingQueue>>
    {
        let call = self
            .queue_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let hold = self.queue_hold_call.map_or(call == 0, |held| held == call);
        let entered = self.queue_entered.clone();
        let release = self.queue_release.clone();
        let result = if let Some(host_queue) = &self.host_queue {
            Ok(host_queue.lock().expect("host queue").clone())
        } else {
            self.queue_results
                .lock()
                .expect("queue results")
                .pop_front()
                .unwrap_or(Err(crate::api::CoreError::Unsupported))
        };
        Box::pin(async move {
            if hold {
                if let (Some(entered), Some(release)) = (entered, release) {
                    entered.notify_one();
                    release.notified().await;
                }
            }
            result
        })
    }
    fn mutate_queue(
        &self,
        _key: &crate::api::SessionKey,
        _item_id: &str,
        action: crate::api::PendingQueueAction,
        _text: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        self.mutate_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entered = self.mutate_entered.clone();
        let release = self.mutate_release.clone();
        let item_id = _item_id.to_owned();
        let text = _text.to_owned();
        let host_queue = self
            .queue_mutate_applies
            .then(|| self.host_queue.clone())
            .flatten();
        let scripted = self
            .queue_mutate_results
            .lock()
            .expect("queue mutate results")
            .pop_front();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            if let Some(host_queue) = host_queue {
                bp132_apply_host_queue_mutation(
                    &mut host_queue.lock().expect("host queue"),
                    &item_id,
                    action,
                    &text,
                );
            }
            if let Some(result) = scripted {
                return result;
            }
            Ok(crate::api::CommandHandle {
                request_id: "req-queue".to_owned(),
                command_id: "cmd-queue".to_owned(),
                status: match action {
                    crate::api::PendingQueueAction::Edit
                    | crate::api::PendingQueueAction::Remove
                    | crate::api::PendingQueueAction::Promote => {
                        crate::api::OnlineStatus::Succeeded
                    }
                },
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            })
        })
    }
    fn interrupt(
        &self,
        key: &crate::api::SessionKey,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        self.interrupt_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let session_id = key.session_id.clone();
        self.interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .push(session_id.clone());
        let entered = self.interrupt_entered.clone();
        let release = self.interrupt_release.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            Ok(crate::api::CommandHandle {
                command_id: format!("cmd-interrupt-{session_id}"),
                request_id: format!("req-interrupt-{session_id}"),
                status: crate::api::OnlineStatus::Succeeded,
                message_id: None,
                delivery_id: None,
                model_selection: None,
                lifecycle_receipt: None,
                question_receipt: None,
            })
        })
    }
    fn wait_for_quiescence(
        &self,
        _key: &crate::api::SessionKey,
        _timeout_ms: u64,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::WaitObservation>>
    {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn resolve_approval(
        &self,
        _host_id: &str,
        _approval_id: &str,
        _approve: bool,
        _digest: &[u8],
        _version: i64,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn answer_questions(
        &self,
        _key: &crate::api::SessionKey,
        _batch: &crate::api::QuestionBatchInfo,
        _answers: Vec<crate::api::QuestionAnswer>,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::CommandHandle>>
    {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn observe(
        &self,
        session: &crate::api::SessionKey,
        _interests: crate::api::ObservationInterests,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::app_state::backend::SessionSubscription>,
    > {
        self.observe_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.observe_times
            .lock()
            .expect("observe times")
            .push(std::time::Instant::now());
        let live = self.observe_live;
        let flaps = self.observe_flaps.load(std::sync::atomic::Ordering::SeqCst);
        let session = session.clone();
        Box::pin(async move {
            let (tx, rx) = tokio::sync::mpsc::channel(4);
            if live {
                // A reattached observation must settle `Live` like a real Host
                // watch: one current State event, then keep the stream open.
                let _ = tx
                    .send(crate::api::SessionEvent {
                        session,
                        observation_id: "obs".into(),
                        generation: 1,
                        delivery: None,
                        preview_range: None,
                        payload: crate::api::SessionEventPayload::Conversation(ViewUpdate::State(
                            SessionState::default(),
                        )),
                    })
                    .await;
                if !flaps {
                    self.observe_senders
                        .lock()
                        .expect("observe senders")
                        .push(tx);
                }
            }
            Ok(crate::app_state::backend::SessionSubscription { events: rx })
        })
    }

    fn set_last_session(
        &self,
        _session: crate::app_state::snapshot::LastSessionRef,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn load_diagnostics(
        &self,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::api::DiagnosticsSnapshot>,
    > {
        let entered = self.diagnostics_entered.clone();
        let release = self.diagnostics_release.clone();
        let capture = self.diagnostics_capture.clone();
        Box::pin(async move {
            if let (Some(entered), Some(release)) = (entered, release) {
                entered.notify_one();
                release.notified().await;
            }
            capture.ok_or(crate::api::CoreError::Unsupported)
        })
    }
    fn export_diagnostics(
        &self,
        _path: &str,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::ExportManifest>>
    {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn attachment_cache_dir(&self) -> Option<std::path::PathBuf> {
        self.attachment_cache_dir.clone()
    }
    fn cached_attachments(
        &self,
    ) -> crate::api::CoreResult<Vec<crate::app_state::backend::CachedAttachment>> {
        Ok(self
            .attachment_cache_records
            .lock()
            .expect("attachment cache records")
            .clone())
    }
    fn record_cached_attachment(
        &self,
        record: &crate::app_state::backend::CachedAttachment,
    ) -> crate::api::CoreResult<()> {
        let mut rows = self
            .attachment_cache_records
            .lock()
            .expect("attachment cache records");
        rows.retain(|row| row.session != record.session || row.cache_key != record.cache_key);
        rows.push(record.clone());
        let budget = self
            .attachment_cache_budget
            .unwrap_or(crate::cache::ATTACHMENT_CACHE_BYTES);
        let mut total: u64 = rows.iter().map(|row| row.bytes).sum();
        if total > budget {
            let mut candidates: Vec<usize> = (0..rows.len())
                .filter(|&index| {
                    rows[index].session != record.session
                        || rows[index].cache_key != record.cache_key
                })
                .collect();
            candidates.sort_by_key(|&index| rows[index].last_accessed_unix_ms);
            let mut remove = std::collections::HashSet::new();
            for index in candidates {
                if total <= budget {
                    break;
                }
                total = total.saturating_sub(rows[index].bytes);
                remove.insert(index);
            }
            for index in &remove {
                let _ = std::fs::remove_file(&rows[*index].local_path);
            }
            let mut index = 0;
            rows.retain(|_| {
                let keep = !remove.contains(&index);
                index += 1;
                keep
            });
        }
        Ok(())
    }
    fn touch_cached_attachment(
        &self,
        key: &crate::api::SessionKey,
        cache_key: &str,
    ) -> crate::api::CoreResult<()> {
        if let Some(row) = self
            .attachment_cache_records
            .lock()
            .expect("attachment cache records")
            .iter_mut()
            .find(|row| &row.session == key && row.cache_key == cache_key)
        {
            row.last_accessed_unix_ms = crate::util::now_unix_ms();
        }
        Ok(())
    }
    fn forget_cached_attachment(
        &self,
        key: &crate::api::SessionKey,
        cache_key: &str,
    ) -> crate::api::CoreResult<()> {
        self.attachment_cache_records
            .lock()
            .expect("attachment cache records")
            .retain(|row| &row.session != key || row.cache_key != cache_key);
        Ok(())
    }
    fn clear_cached_attachments(&self) -> crate::api::CoreResult<()> {
        let mut rows = self
            .attachment_cache_records
            .lock()
            .expect("attachment cache records");
        for row in rows.drain(..) {
            let _ = std::fs::remove_file(row.local_path);
        }
        Ok(())
    }
    fn remote_fs_capabilities(
        &self,
        _host_id: &str,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::api::RemoteFsCapabilities>,
    > {
        let call = self
            .caps_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let entered = self.caps_entered.clone();
        let release = self.caps_release.clone();
        Box::pin(async move {
            // Gate only the first call so a test can hold one composer update
            // at the Host round trip while a later update applies immediately.
            if call == 0 {
                if let Some(entered) = entered {
                    entered.notify_waiters();
                }
                if let Some(release) = release {
                    release.notified().await;
                }
            }
            Ok(crate::api::RemoteFsCapabilities {
                browse: self.remote_fs_browse,
                mkdir: false,
                file_attachments: false,
                composer_commands: false,
            })
        })
    }

    fn search_workspace_files(
        &self,
        _host_id: &str,
        root_path: &str,
        _query: &str,
        _limit: u32,
    ) -> crate::app_state::backend::BoxFuture<
        '_,
        crate::api::CoreResult<crate::api::WorkspaceSearchPage>,
    > {
        self.search_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        let root = root_path.to_owned();
        Box::pin(async move {
            Ok(crate::api::WorkspaceSearchPage {
                canonical_root: root,
                entries: Vec::new(),
                truncated: false,
            })
        })
    }

    fn download_attachment(
        &self,
        request: crate::app_state::backend::AttachmentRequest,
        _progress: tokio::sync::mpsc::UnboundedSender<crate::api::DownloadProgress>,
        cancel: crate::api::Cancellation,
    ) -> crate::app_state::backend::BoxFuture<'_, crate::api::CoreResult<crate::api::DownloadOutcome>>
    {
        self.download_calls
            .fetch_add(1, std::sync::atomic::Ordering::SeqCst);
        self.download_references
            .lock()
            .expect("download references")
            .push(request.reference.clone());
        if let Some(script) = &self.download_script {
            let next = script.lock().expect("download script").pop_front();
            return Box::pin(async move {
                next.unwrap_or_else(|| {
                    Err(crate::api::CoreError::Internal(
                        "download script exhausted".into(),
                    ))
                })
            });
        }
        let release = Arc::clone(&self.download_release);
        let gate = self
            .download_gates
            .lock()
            .expect("download gates")
            .pop_front();
        Box::pin(async move {
            match gate {
                Some(gate) => gate.notified().await,
                None => release.notified().await,
            }
            if cancel.is_cancelled() {
                return Err(crate::api::CoreError::Cancelled);
            }
            Ok(crate::api::DownloadOutcome {
                path: std::path::PathBuf::from(format!(
                    "{}/{}",
                    request.destination,
                    request.file_name.as_deref().unwrap_or("file.bin")
                )),
                name: request
                    .file_name
                    .unwrap_or_else(|| request.reference.clone()),
                bytes: 12,
                sha256: "deadbeef".into(),
                media_type: "text/plain".into(),
                verified: true,
            })
        })
    }
}

#[tokio::test]
async fn a_second_older_history_request_joins_the_one_in_flight() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host", "session-a"),
        })
        .await
        .expect("open");

    // The header button and the scroll prefetch can both ask for the older page
    // in the same frame. One read is enough; a second one overwrites the first
    // request slot, so the first reply clears the spinner and the surviving page
    // is dropped without an error.
    let first = tokio::spawn({
        let controller = controller.clone();
        async move { controller.dispatch(AppAction::LoadOlderHistory).await }
    });
    backend.history_entered.notified().await;
    let second = tokio::spawn({
        let controller = controller.clone();
        async move { controller.dispatch(AppAction::LoadOlderHistory).await }
    });
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    assert_eq!(
        backend
            .history_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the same page must not be requested twice"
    );
    assert!(conversation(&controller).history.loading);

    backend.history_release.notify_waiters();
    first.await.expect("first join").expect("first");
    second.await.expect("second join").expect("second");
    assert!(!conversation(&controller).history.loading);
}

#[tokio::test]
async fn stale_older_history_and_send_do_not_corrupt_newly_opened_conversation() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let c1 = controller.clone();
    let history_task = tokio::spawn(async move { c1.dispatch(AppAction::LoadOlderHistory).await });
    backend.history_entered.notified().await;

    let c2 = controller.clone();
    let send_task = tokio::spawn(async move {
        c2.dispatch(AppAction::SendMessage {
            text: "from a".into(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
    });
    backend.send_entered.notified().await;

    // User switches to session B while session A's history load and send are in flight.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");

    backend.history_release.notify_one();
    backend.send_release.notify_one();
    let _ = history_task.await.expect("history join");
    let _ = send_task.await.expect("send join");

    let snap = conversation(&controller);
    assert_eq!(snap.session, Some(session_b));
    assert!(
        snap.timeline.is_empty(),
        "stale session-a history leaked into session-b: {:?}",
        snap.timeline
    );
    assert!(!snap.history.loading);
    assert!(
        snap.command.command_id.is_none(),
        "stale session-a command receipt leaked into session-b: {:?}",
        snap.command
    );
}

#[tokio::test]
async fn stale_draft_load_does_not_overwrite_a_reopened_conversation() {
    let mut backend = BarrierBackend::new();
    backend.draft_entered = Some(Arc::new(tokio::sync::Notify::new()));
    backend.draft_release = Some(Arc::new(tokio::sync::Notify::new()));
    backend.draft_value = Some("stale draft".to_owned());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let load = controller.clone();
    let target = session_a.clone();
    let task = tokio::spawn(async move {
        load.dispatch(AppAction::LoadDraft { session: target })
            .await
    });
    backend
        .draft_entered
        .as_ref()
        .expect("draft gate")
        .notified()
        .await;

    controller
        .dispatch(AppAction::OpenConversation { session: session_b })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation { session: session_a })
        .await
        .expect("reopen a");
    backend
        .draft_release
        .as_ref()
        .expect("draft gate")
        .notify_one();
    task.await.expect("join load").expect("load draft");

    let reopened = conversation(&controller);
    assert!(
        reopened.draft.is_none(),
        "a draft read started by an earlier opening must not land in the reopen: {:?}",
        reopened.draft
    );
}

#[tokio::test]
async fn stale_retained_send_recovery_does_not_settle_a_reopened_conversation() {
    let mut backend = BarrierBackend::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.recovery_entered = Some(entered.clone());
    backend.recovery_release = Some(release.clone());
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: "send-stale".to_owned(),
        session: crate::api::SessionKey {
            host_id: "host".to_owned(),
            session_id: "session-a".to_owned(),
        },
        reply: None,
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-stale".to_owned(),
            command_id: "cmd-stale".to_owned(),
            status: crate::api::OnlineStatus::Succeeded,
            message_id: Some("msg-stale".to_owned()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: None,
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let recover = controller.clone();
    let task = tokio::spawn(async move {
        recover
            .dispatch(AppAction::RecoverRetainedSend {
                operation_id: "send-stale".to_owned(),
                follow: true,
            })
            .await
    });
    entered.notified().await;

    controller
        .dispatch(AppAction::OpenConversation { session: session_b })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation { session: session_a })
        .await
        .expect("reopen a");
    release.notify_one();
    task.await
        .expect("join recover")
        .expect("recover retained send");

    let reopened = conversation(&controller);
    assert!(
        reopened.command.command_id.is_none(),
        "a recovered receipt from an earlier opening must not settle the reopen: {:?}",
        reopened.command
    );
    assert!(
        reopened.timeline.is_empty(),
        "a recovered message from an earlier opening must not enter the reopen: {:?}",
        reopened.timeline
    );
}

#[tokio::test]
async fn quota_draft_restores_for_the_original_session_after_a_switch() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Quota;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let send = controller.clone();
    let task = tokio::spawn(async move {
        send.dispatch(AppAction::SendMessage {
            text: "typed in a".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
    });
    backend.send_entered.notified().await;

    controller
        .dispatch(AppAction::OpenConversation { session: session_b })
        .await
        .expect("open b");
    backend.send_release.notify_one();
    let error = task.await.expect("join send").expect_err("quota block");
    assert_eq!(error.code, ErrorCode::QuotaExhausted);

    assert_eq!(
        backend
            .saved_drafts
            .lock()
            .expect("saved drafts")
            .get("host/session-a")
            .map(String::as_str),
        Some("typed in a"),
        "the quota failure must restore the draft for the original session, not the new one"
    );
    let current = conversation(&controller);
    assert_eq!(current.session, Some(SessionRef::new("host", "session-b")));
    assert!(current.draft.is_none());
}

#[tokio::test]
async fn forgetting_identity_closes_the_open_conversation() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    assert!(conversation(&controller).session.is_some());
    controller
        .dispatch(AppAction::ForgetLocalDevice)
        .await
        .expect("forget");
    let snap = conversation(&controller);
    assert!(snap.session.is_none());
    assert!(snap.timeline.is_empty());
}

#[tokio::test]
async fn cancelling_attachment_wakes_transfer_waiter_immediately() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-a");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");

    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: session.clone(),
            attachment_ref: "att-1".into(),
            destination: "/tmp/att-1".into(),
            file_name: None,
            overwrite: true,
            media_type: "text/plain".into(),
            name: "a.txt".into(),
        })
        .await
        .expect("begin");

    let waiter_ctrl = controller.clone();
    let waiter_session = session.clone();
    let waiter = tokio::spawn(async move {
        waiter_ctrl
            .dispatch(AppAction::AttachmentTransfer {
                session: waiter_session,
                attachment_ref: "att-1".into(),
                timeout_ms: 5_000,
            })
            .await
    });
    tokio::task::yield_now().await;

    controller
        .dispatch(AppAction::CancelAttachment {
            session,
            attachment_ref: "att-1".into(),
        })
        .await
        .expect("cancel");

    let result = tokio::time::timeout(Duration::from_millis(200), waiter).await;
    backend.download_release.notify_waiters();
    assert!(
        result.is_ok(),
        "AttachmentTransfer did not wake promptly after CancelAttachment"
    );
    result.unwrap().expect("join").expect("transfer");
}

#[tokio::test]
async fn close_and_reopen_same_session_fences_stale_generation_deltas() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let deltas = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&deltas);
    let _sub = controller.subscribe(Arc::new(move |event: AppEvent| {
        if let AppEvent::Delta(delta) = event {
            recorded.lock().expect("deltas").push(delta);
        }
    }));

    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open 1");
    let gen1 = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    // Close and immediately reopen the exact same session (ABA).
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open 2");
    let gen2 = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();
    assert_ne!(gen1, gen2);

    let before_deltas = deltas.lock().expect("deltas").len();
    // A late event from the old observation task (gen1) for the SAME session
    // must be dropped at the Core boundary without emitting any LiveDelta.
    controller.shared.apply_event(
        gen1,
        crate::api::SessionEvent {
            session: session.key(),
            observation_id: "obs-old".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload: crate::api::SessionEventPayload::Conversation(
                crate::conversation::ViewUpdate::AttemptEnded {
                    attempt: whalerein_proto::AttemptRef {
                        attempt_id: "old-attempt".into(),
                        ..Default::default()
                    }
                    .into(),
                    outcome: crate::conversation::AttemptOutcome::Committed,
                },
            ),
        },
    );
    let after_deltas = deltas.lock().expect("deltas").len();
    assert_eq!(
        before_deltas, after_deltas,
        "stale observation generation must not emit LiveDelta even for the same session"
    );
}

#[tokio::test]
async fn two_sessions_can_download_and_cancel_the_same_attachment_ref_independently() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let s1 = SessionRef::new("host", "session-1");
    let s2 = SessionRef::new("host", "session-2");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");

    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: s1.clone(),
            attachment_ref: "att-shared".into(),
            destination: "/tmp/s1".into(),
            file_name: Some("one.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "one.txt".into(),
        })
        .await
        .expect("begin s1");
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: s2.clone(),
            attachment_ref: "att-shared".into(),
            destination: "/tmp/s2".into(),
            file_name: Some("two.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "two.txt".into(),
        })
        .await
        .expect("begin s2");

    // Yield so both background download tasks reach the release barrier.
    tokio::task::yield_now().await;
    assert_eq!(all(&controller).attachments.transfers.len(), 2);

    // Cancelling session 1 must not cancel session 2's download.
    controller
        .dispatch(AppAction::CancelAttachment {
            session: s1.clone(),
            attachment_ref: "att-shared".into(),
        })
        .await
        .expect("cancel s1");

    backend.download_release.notify_waiters();

    controller
        .dispatch(AppAction::AttachmentTransfer {
            session: s2.clone(),
            attachment_ref: "att-shared".into(),
            timeout_ms: 5_000,
        })
        .await
        .expect("wait s2");

    let transfers = all(&controller).attachments.transfers;
    let t1 = transfers
        .iter()
        .find(|t| t.session == s1 && t.attachment_ref == "att-shared")
        .expect("s1 transfer");
    let t2 = transfers
        .iter()
        .find(|t| t.session == s2 && t.attachment_ref == "att-shared")
        .expect("s2 transfer");
    assert_eq!(t1.state, TransferState::Cancelled);
    assert_eq!(t2.state, TransferState::Completed);
    assert_eq!(t2.local_path.as_deref(), Some("/tmp/s2/two.txt"));
}

#[tokio::test]
async fn late_create_fork_and_select_model_results_are_fenced_after_scope_change() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    let s1 = SessionRef::new("host-a", "session-1");
    let s2 = SessionRef::new("host-b", "session-2");

    // 1. Delayed SelectModelAt on host-a/session-1 after switching to host-b/session-2.
    controller
        .dispatch(AppAction::OpenConversation {
            session: s1.clone(),
        })
        .await
        .expect("open s1");
    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: s1.clone(),
        })
        .await
        .expect("load catalog");
    let select_ctrl = controller.clone();
    let select_session = s1.clone();
    let select_task = tokio::spawn(async move {
        select_ctrl
            .dispatch(AppAction::SelectModelAt {
                session: select_session,
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("high".into()),
            })
            .await
    });
    backend.select_entered.notified().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: s2.clone(),
        })
        .await
        .expect("switch to s2");
    backend.select_release.notify_one();
    select_task.await.expect("join select").expect("select ok");
    let mgmt = all(&controller).session_management;
    assert_eq!(mgmt.session, Some(s2.clone()));
    assert_eq!(mgmt.selection.status, MutationStatus::Idle);
    assert!(mgmt.selection.command.is_none());

    // 2. Delayed CreateSession on host-a after switching to host-b/session-2.
    let create_ctrl = controller.clone();
    let create_task = tokio::spawn(async move {
        create_ctrl
            .dispatch(AppAction::CreateSession {
                host_id: "host-a".into(),
                request: crate::app_state::snapshot::SessionCreateRequest::default(),
            })
            .await
    });
    backend.create_entered.notified().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: s1.clone(),
        })
        .await
        .expect("switch to s1 after create");
    backend.create_release.notify_one();
    create_task.await.expect("join create").expect("create ok");
    let mgmt = all(&controller).session_management;
    assert_eq!(mgmt.session, Some(s1.clone()));
    assert_eq!(mgmt.create.status, MutationStatus::Idle);
    assert!(mgmt.create.session_id.is_none());
    let retained = mgmt
        .retained_mutation
        .expect("confirmed create is retained");
    assert_eq!(retained.kind, "create");
    assert_eq!(retained.host_id, "host-a");
    assert_eq!(retained.session_id, "created-on-host-a");

    // 3. Delayed ForkSessionAt on host-a/session-1 after switching to
    // host-a/session-1 while the fork is in flight. Fork itself no longer
    // rebinds the management scope, but the in-flight result is still fenced
    // from the new scope and retained independently.
    let fork_ctrl = controller.clone();
    let fork_session = s1.clone();
    let fork_task = tokio::spawn(async move {
        fork_ctrl
            .dispatch(AppAction::ForkSessionAt {
                session: fork_session,
            })
            .await
    });
    backend.fork_entered.notified().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: s2.clone(),
        })
        .await
        .expect("switch to s2 after fork");
    backend.fork_release.notify_one();
    fork_task.await.expect("join fork").expect("fork ok");
    let mgmt = all(&controller).session_management;
    assert_eq!(mgmt.session, Some(s2));
    assert_eq!(mgmt.fork.status, MutationStatus::Idle);
    assert!(mgmt.fork.child_session_id.is_none());
    let retained = mgmt.retained_mutation.expect("confirmed fork is retained");
    assert_eq!(retained.kind, "fork");
    assert_eq!(retained.host_id, "host-a");
    assert_eq!(retained.session_id, "child-of-session-1");
}

#[tokio::test]
async fn a_confirmed_create_records_the_create_preference_for_the_host() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("load sessions");
    controller
        .dispatch(AppAction::CreateSession {
            host_id: "host-local".to_owned(),
            request: crate::app_state::snapshot::SessionCreateRequest {
                cwd: Some("/work/alpha/new".to_owned()),
                instance_id: Some("agent-1".to_owned()),
                ..Default::default()
            },
        })
        .await
        .expect("create");
    let list = all(&controller).session_list;
    assert_eq!(list.create_agent_id.as_deref(), Some("agent-1"));
    assert_eq!(list.create_cwd.as_deref(), Some("/work/alpha/new"));
    assert!(!list.create_cwd_explicit_default);

    // A fresh list load reads the preference back from the persisted copy
    // instead of relying on the in-memory projection.
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("reload sessions");
    let list = all(&controller).session_list;
    assert_eq!(list.create_agent_id.as_deref(), Some("agent-1"));
    assert_eq!(list.create_cwd.as_deref(), Some("/work/alpha/new"));
}

#[tokio::test]
async fn a_confirmed_create_with_agent_defaults_records_the_explicit_choice() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("load sessions");
    controller
        .dispatch(AppAction::CreateSession {
            host_id: "host-local".to_owned(),
            request: crate::app_state::snapshot::SessionCreateRequest {
                instance_id: Some("agent-1".to_owned()),
                ..Default::default()
            },
        })
        .await
        .expect("create");
    let list = all(&controller).session_list;
    assert_eq!(list.create_agent_id.as_deref(), Some("agent-1"));
    assert!(list.create_cwd_explicit_default);
}

#[tokio::test]
async fn a_rejected_create_does_not_record_the_create_preference() {
    let controller = scenario_controller_with_behavior(
        "sessions.multi-workspace",
        crate::app_state::scenario::ScenarioBehavior {
            create_revoked: true,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("load sessions");
    controller
        .dispatch(AppAction::CreateSession {
            host_id: "host-local".to_owned(),
            request: crate::app_state::snapshot::SessionCreateRequest {
                cwd: Some("/work/alpha/new".to_owned()),
                instance_id: Some("agent-1".to_owned()),
                ..Default::default()
            },
        })
        .await
        .expect_err("a rejected create fails");
    let list = all(&controller).session_list;
    assert_eq!(list.create_agent_id, None);
    assert_eq!(list.create_cwd.as_deref(), Some("/work/"));
    assert!(!list.create_cwd_explicit_default);
}

#[tokio::test]
async fn a_fork_does_not_record_the_create_preference() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".to_owned(),
        })
        .await
        .expect("load sessions");
    controller
        .dispatch(AppAction::ForkSession)
        .await
        .expect("fork");
    let list = all(&controller).session_list;
    assert_eq!(list.create_agent_id, None);
    assert!(!list.create_cwd_explicit_default);
}

#[tokio::test]
async fn a_late_create_result_does_not_insert_a_row_after_identity_reset() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host-a"));
    backend.sessions = Some(crate::api::SessionList {
        sessions: Vec::new(),
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());

    let create = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::CreateSession {
                    host_id: "host-a".into(),
                    request: crate::app_state::snapshot::SessionCreateRequest::default(),
                })
                .await
        })
    };
    backend.create_entered.notified().await;

    controller
        .dispatch(AppAction::ForgetLocalDevice)
        .await
        .expect("reset identity");
    // The new scope has the same Host id loaded before the old create returns.
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-a".into(),
        })
        .await
        .expect("load sessions for the new scope");
    backend.create_release.notify_one();
    create
        .await
        .expect("join create")
        .expect("a fenced create result is still acknowledged");

    let rows = all(&controller).session_list.rows;
    assert!(
        rows.iter().all(|row| row.session_id != "created-on-host-a"),
        "a create started before identity reset must not insert a row into the new scope: {rows:?}"
    );
    let mgmt = all(&controller).session_management;
    assert!(mgmt.create.session_id.is_none());
    assert!(mgmt.retained_mutation.is_none());
}

#[tokio::test]
async fn forking_another_session_keeps_the_management_scope_on_the_open_session() {
    let (controller, _) = scenario_controller("sessions.multi-workspace");
    let open = SessionRef::new("host-local", "session-a");
    let target = SessionRef::new("host-local", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: open.clone(),
        })
        .await
        .expect("open session a");
    let before = all(&controller).session_management.session;
    assert_eq!(before, Some(open.clone()));

    controller
        .dispatch(AppAction::ForkSessionAt { session: target })
        .await
        .expect("fork session b");
    wait_until(&controller, |controller| {
        all(controller).session_management.fork.status == MutationStatus::Confirmed
    })
    .await;

    let management = all(&controller).session_management;
    assert_eq!(
        management.session,
        Some(open),
        "forking another session must not rebind the inspected management scope"
    );
    let fork = management.fork;
    assert_eq!(fork.child_session_id.as_deref(), Some("session-b-fork"));
    let retained = management
        .retained_mutation
        .expect("confirmed fork is retained");
    assert_eq!(retained.kind, "fork");
    assert_eq!(retained.host_id, "host-local");
    assert_eq!(retained.session_id, "session-b-fork");
}

fn gpt_session_model(effort: &str) -> crate::api::SessionModel {
    crate::api::SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: false,
        next: Some(crate::api::ModelChoice {
            provider: "openai".into(),
            model: "gpt".into(),
            effort: Some(effort.into()),
        }),
        pending_known: true,
    }
}

#[tokio::test]
async fn select_model_read_back_survives_a_passive_read_started_while_selecting() {
    let mut backend = BarrierBackend::new();
    let read_entered = Arc::new(tokio::sync::Notify::new());
    let read_release = Arc::new(tokio::sync::Notify::new());
    backend.read_model_entered = Some(Arc::clone(&read_entered));
    backend.read_model_release = Some(Arc::clone(&read_release));
    backend
        .session_models
        .lock()
        .expect("session models")
        .extend([
            // Passive catalog read: the model before the selection took effect.
            Ok(gpt_session_model("low")),
            // Selection read-back: the authoritative post-selection model.
            Ok(gpt_session_model("high")),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-a", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open conversation");
    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: session.clone(),
        })
        .await
        .expect("load catalog");

    let select_controller = controller.clone();
    let select_session = session.clone();
    let select_task = tokio::spawn(async move {
        select_controller
            .dispatch(AppAction::SelectModelAt {
                session: select_session,
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("high".into()),
            })
            .await
    });
    backend.select_entered.notified().await;

    // A catalog load starts the passive model read while the selection is in flight.
    let catalog_controller = controller.clone();
    let catalog_task = tokio::spawn(async move {
        catalog_controller
            .dispatch(AppAction::LoadModelCatalog)
            .await
    });
    read_entered.notified().await;

    // Let the selection confirm and apply its read-back before the passive read
    // returns the pre-selection model.
    backend.select_release.notify_one();
    select_task.await.expect("join select").expect("select ok");
    read_release.notify_one();
    catalog_task
        .await
        .expect("join catalog")
        .expect("catalog ok");

    let management = all(&controller).session_management;
    assert_eq!(management.selection.status, MutationStatus::Confirmed);
    assert_eq!(
        management
            .picker
            .as_ref()
            .and_then(|picker| picker.effective.as_ref())
            .and_then(|effective| effective.effort.as_deref()),
        Some("high"),
        "the picker badge must show the confirmed choice"
    );
    assert_eq!(
        management
            .effective_model
            .as_ref()
            .and_then(|effective| effective.effort.as_deref()),
        Some("high")
    );
    assert_eq!(
        management
            .session_model
            .as_ref()
            .and_then(|model| model.next.as_ref())
            .and_then(|next| next.effort.as_deref()),
        Some("high")
    );
    assert_eq!(
        backend
            .read_model_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "confirming a receipt with a selected choice must not trigger a redundant read-back"
    );
    let persisted = backend
        .cached_session_models
        .lock()
        .expect("cached session models")
        .get(&("host-a".to_owned(), "session-1".to_owned()))
        .cloned()
        .expect("the confirmed selection is persisted");
    assert_eq!(
        persisted
            .next
            .as_ref()
            .and_then(|next| next.effort.as_deref()),
        Some("high"),
        "a stale passive model read must not overwrite the persisted confirmed selection"
    );
}

#[tokio::test]
async fn late_selection_after_scope_switch_does_not_read_or_pollute_the_new_session() {
    let backend = BarrierBackend::new();
    backend
        .session_models
        .lock()
        .expect("session models")
        .extend([
            // Session B's model loaded after the scope switch.
            Ok(gpt_session_model("low")),
            // A stale read-back for session A if the superseded selection ran one.
            Ok(gpt_session_model("high")),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let s1 = SessionRef::new("host-a", "session-1");
    let s2 = SessionRef::new("host-b", "session-2");

    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: s1.clone(),
        })
        .await
        .expect("load catalog for s1");
    let select_controller = controller.clone();
    let select_session = s1.clone();
    let select_task = tokio::spawn(async move {
        select_controller
            .dispatch(AppAction::SelectModelAt {
                session: select_session,
                provider: "openai".into(),
                model: "gpt".into(),
                effort: Some("high".into()),
            })
            .await
    });
    backend.select_entered.notified().await;

    // Switch to session B and load its model while A's selection is in flight.
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: s2.clone(),
        })
        .await
        .expect("load session B model");
    // No conversation is open, so a model load for another session binds the
    // session-keyed inspection projection, not the active management slot.
    let before = all(&controller).session_management;
    assert_eq!(
        before.session, None,
        "inspection must not bind the active session slot"
    );
    let before_inspection = before.inspection.as_ref().expect("inspected session");
    assert_eq!(before_inspection.session, s2);
    assert_eq!(
        before_inspection
            .session_model
            .as_ref()
            .and_then(|model| model.next.as_ref())
            .and_then(|next| next.effort.as_deref()),
        Some("low")
    );

    backend.select_release.notify_one();
    select_task.await.expect("join select").expect("select ok");

    let management = all(&controller).session_management;
    assert_eq!(management.session, None);
    assert_eq!(
        management.selection.status,
        MutationStatus::Idle,
        "a superseded selection must stay idle"
    );
    assert!(management.selection.command.is_none());
    let inspection = management
        .inspection
        .as_ref()
        .expect("inspection projection");
    assert_eq!(inspection.session, s2);
    assert_eq!(
        inspection
            .session_model
            .as_ref()
            .and_then(|model| model.next.as_ref())
            .and_then(|next| next.effort.as_deref()),
        Some("low"),
        "the late selection on session A must not write session B's model"
    );
    assert!(
        inspection.picker.is_none(),
        "session B has no catalog, so the selection badge cannot leak into it"
    );
    assert_eq!(
        backend
            .read_model_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a superseded selection must skip read-back entirely"
    );
}

#[tokio::test]
async fn forget_device_cancels_in_flight_attachment_downloads() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");

    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: session.clone(),
            attachment_ref: "att-1".into(),
            destination: "/tmp/att-1".into(),
            file_name: Some("att-1.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "att-1.txt".into(),
        })
        .await
        .expect("begin download");

    tokio::task::yield_now().await;
    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget device");

    backend.download_release.notify_waiters();
    tokio::task::yield_now().await;

    // Identity reset clears the cancelled transfer projection rather than
    // leaving the previous identity's attachment metadata visible.
    assert!(
        all(&controller)
            .attachments
            .transfers
            .iter()
            .all(|transfer| transfer.session != session || transfer.attachment_ref != "att-1"),
        "forget must clear the cancelled transfer projection"
    );
}

#[tokio::test]
async fn identity_reset_during_download_begin_never_starts_a_transfer() {
    let entered = Arc::new(std::sync::Barrier::new(2));
    let release = Arc::new(std::sync::Barrier::new(2));
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    let controller = AppController::new(Arc::new(backend));
    let session = SessionRef::new("host", "session-reset-begin");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");
    let begin_controller = controller.clone();
    let begin_session = session.clone();
    let entered_thread = Arc::clone(&entered);
    let release_thread = Arc::clone(&release);

    let handle = std::thread::spawn(move || {
        let gate = move || {
            entered_thread.wait();
            release_thread.wait();
        };
        begin_controller.begin_attachment_download_with_gate(
            &begin_session,
            "att-reset-begin",
            "/tmp/whalerein-att-reset-begin".into(),
            Some("reset.txt".into()),
            true,
            "text/plain",
            "reset.txt",
            &gate,
        )
    });

    entered.wait();
    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget device");
    release.wait();
    handle.join().expect("join begin").expect("begin download");

    assert!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .is_empty(),
        "a download registered before reset must not survive the reset gap"
    );
}

fn seed_reconcile_projections(
    controller: &AppController,
    host_id: &str,
    session_id: &str,
) -> crate::api::Cancellation {
    let session = SessionRef::new(host_id, session_id);
    controller.shared.update(|state| {
        let load = state.session_list.begin_load(host_id);
        state.session_list.apply_page(
            load,
            host_id,
            &crate::api::SessionList {
                sessions: vec![crate::api::SessionSummary {
                    session_id: session_id.to_owned(),
                    title: "Reconcile".to_owned(),
                    cwd: "/work".to_owned(),
                    created_at_unix_ms: 1,
                    updated_at_unix_ms: 2,
                    running: false,
                    agent_available: true,
                    blank: false,
                    parent_session_id: String::new(),
                    origin: String::new(),
                    history_cursor: String::new(),
                    source_capabilities: None,
                    queued_prompts: 0,
                    archived: false,
                    instance_id: "agent".to_owned(),
                    needs_confirmation: false,
                }],
                source: "remote".to_owned(),
                complete: true,
                next_cursor: None,
                archived_count: 0,
                workspaces: Vec::new(),
            },
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.conversation.open(&session);
        state
            .session_management
            .set_scope(host_id, Some(session_id));
        state
            .attachments
            .begin_download(&session, "att-reconcile", "file.txt", "text/plain");
    });
    let cancellation = crate::api::Cancellation::new();
    controller
        .shared
        .downloads
        .lock()
        .expect("download lock")
        .insert((session, "att-reconcile".into()), cancellation.clone());
    cancellation
}

#[tokio::test]
async fn host_reconciliation_clears_projections_and_cancels_downloads_for_every_trigger() {
    #[derive(Clone, Copy, Debug)]
    enum Trigger {
        ShellLoadRemoval,
        CloudAccountChange,
        IdentityReset,
    }

    let host_id = "host-reconcile";
    let session_id = "session-reconcile";

    for trigger in [
        Trigger::ShellLoadRemoval,
        Trigger::CloudAccountChange,
        Trigger::IdentityReset,
    ] {
        let mut account_b = crate::app_state::scenario::scenario_cloud_account();
        account_b.account_id = "account-b".into();
        let (controller, backend) = match trigger {
            Trigger::ShellLoadRemoval => {
                let mut empty_shell = paired_host_shell(host_id);
                empty_shell.hosts.clear();
                let mut backend = BarrierBackend::new();
                backend.shell_sequence =
                    Some(std::sync::Mutex::new(std::collections::VecDeque::from([
                        paired_host_shell(host_id),
                        empty_shell,
                    ])));
                let backend = Arc::new(backend);
                let controller = AppController::new(backend.clone());
                controller
                    .dispatch(AppAction::RefreshShell)
                    .await
                    .expect("initial shell");
                (controller, backend)
            }
            Trigger::CloudAccountChange => {
                let mut account_a = crate::app_state::scenario::scenario_cloud_account();
                account_a.account_id = "account-a".into();
                let mut backend = BarrierBackend::new();
                backend.shell_first = Some(crate::app_state::backend::ShellStatus {
                    signed_in: true,
                    service: "whalerein_cloud".into(),
                    cloud: crate::app_state::snapshot::CloudSnapshot {
                        account: Some(account_a.clone()),
                        ..Default::default()
                    },
                    hosts: vec![crate::api::HostInfo {
                        host_id: host_id.to_owned(),
                        display_name: "Cloud Host".into(),
                        online: true,
                        ..Default::default()
                    }],
                    ..Default::default()
                });
                *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
                let backend = Arc::new(backend);
                let controller = AppController::new(backend.clone());
                controller
                    .dispatch(AppAction::RefreshShell)
                    .await
                    .expect("cloud shell");
                (controller, backend)
            }
            Trigger::IdentityReset => {
                let mut backend = BarrierBackend::new();
                backend.shell_first = Some(paired_host_shell(host_id));
                let backend = Arc::new(backend);
                let controller = AppController::new(backend.clone());
                controller
                    .dispatch(AppAction::RefreshShell)
                    .await
                    .expect("shell");
                (controller, backend)
            }
        };

        let cancellation = seed_reconcile_projections(&controller, host_id, session_id);

        match trigger {
            Trigger::ShellLoadRemoval => {
                controller
                    .dispatch(AppAction::RefreshShell)
                    .await
                    .expect("host removal shell");
            }
            Trigger::CloudAccountChange => {
                *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
                controller
                    .dispatch(AppAction::RefreshCloudAccount)
                    .await
                    .expect("account switch");
            }
            Trigger::IdentityReset => {
                controller
                    .dispatch(AppAction::ForgetDevice)
                    .await
                    .expect("forget device");
            }
        }

        let snapshots = all(&controller);
        assert!(
            snapshots.session_list.rows.is_empty(),
            "{trigger:?}: session rows must be cleared"
        );
        assert!(
            snapshots.conversation.session.is_none(),
            "{trigger:?}: conversation must be cleared"
        );
        assert!(
            snapshots.session_management.host_id.is_empty(),
            "{trigger:?}: management projection must be cleared"
        );
        assert!(
            snapshots.attachments.transfers.is_empty(),
            "{trigger:?}: attachment projections must be cleared"
        );
        assert!(
            cancellation.is_cancelled(),
            "{trigger:?}: in-flight download must be cancelled"
        );
        assert!(
            controller
                .shared
                .downloads
                .lock()
                .expect("download lock")
                .is_empty(),
            "{trigger:?}: cancelled download entry must be removed"
        );
    }
}

#[tokio::test]
async fn removing_a_host_cancels_its_in_flight_attachment_downloads() {
    let host_shell = crate::app_state::backend::ShellStatus {
        paired: true,
        hosts: vec![crate::api::HostInfo {
            host_id: "host-a".into(),
            display_name: "Host A".into(),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    };
    let empty_shell = crate::app_state::backend::ShellStatus {
        paired: true,
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        host_shell,
        empty_shell,
    ])));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");
    let session = SessionRef::new("host-a", "session-1");
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: session.clone(),
            attachment_ref: "att-host-removal".into(),
            destination: "/tmp/att-host-removal".into(),
            file_name: Some("att.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "att.txt".into(),
        })
        .await
        .expect("begin download");
    tokio::task::yield_now().await;
    assert_eq!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .len(),
        1
    );

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("host removal shell");

    assert!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .is_empty(),
        "a Host removed by the shell load must cancel its in-flight download"
    );
    backend.download_release.notify_waiters();
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn begin_after_host_removal_does_not_resurrect_a_transfer() {
    let empty_shell = crate::app_state::backend::ShellStatus {
        paired: true,
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_sequence = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        paired_host_shell("host-a"),
        empty_shell,
    ])));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("host removal shell");

    let session = SessionRef::new("host-a", "session-1");
    let error = controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: session.clone(),
            attachment_ref: "att-after-removal".into(),
            destination: "/tmp/att-after-removal".into(),
            file_name: Some("att.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "att.txt".into(),
        })
        .await
        .expect_err("a removed Host must not start a download");
    assert_eq!(error.code, crate::app_state::error::ErrorCode::NotFound);
    tokio::task::yield_now().await;

    let transfers = all(&controller).attachments.transfers;
    assert!(
        transfers.iter().all(|transfer| transfer.session != session
            || transfer.attachment_ref != "att-after-removal"),
        "a removed Host must not regain an attachment transfer"
    );
    assert!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .is_empty(),
        "a removed Host must not register a download cancellation"
    );
    assert_eq!(
        backend
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the backend must not be asked to download for a removed Host"
    );
}

#[tokio::test]
async fn changing_cloud_account_cancels_previous_host_downloads() {
    let mut account_a = crate::app_state::scenario::scenario_cloud_account();
    account_a.account_id = "account-a".into();
    let mut account_b = account_a.clone();
    account_b.account_id = "account-b".into();
    let cloud_shell = crate::app_state::backend::ShellStatus {
        signed_in: true,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account_a.clone()),
            ..Default::default()
        },
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".into(),
            display_name: "Cloud Host".into(),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell);
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    let session = SessionRef::new("host-cloud", "session-cloud");
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session,
            attachment_ref: "att-cloud-account".into(),
            destination: "/tmp/att-cloud-account".into(),
            file_name: Some("att.txt".into()),
            overwrite: true,
            media_type: "text/plain".into(),
            name: "att.txt".into(),
        })
        .await
        .expect("begin download");
    tokio::task::yield_now().await;
    assert_eq!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .len(),
        1
    );

    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::RefreshCloudAccount)
        .await
        .expect("account switch");

    assert!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .is_empty(),
        "a Cloud account change must cancel the previous Host's downloads"
    );
    backend.download_release.notify_waiters();
    tokio::task::yield_now().await;
}

#[tokio::test]
async fn send_message_still_settles_after_pause_of_same_session() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;

    // Backgrounding/pausing the same open session bumps the watch generation
    // while keeping the session open and its optimistic bubble visible.
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");

    // Releasing the send RPC must still settle the optimistic bubble to Committed.
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    let conv = all(&controller).conversation;
    let item = conv
        .timeline
        .iter()
        .find(|item| item.item_id == "msg-session-1")
        .expect("in-flight send must settle to committed message even after PauseConversation");
    assert_eq!(item.state, ItemState::Committed);
}

#[tokio::test]
async fn forgetting_a_device_keeps_the_signed_in_cloud_account() {
    let backend = BarrierBackend::new();
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    assert!(shell(&controller).cloud.account.is_some());

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");

    assert!(
        shell(&controller).cloud.account.is_some(),
        "forgetting the device must not sign the Cloud account out"
    );
}

#[tokio::test]
async fn a_late_cloud_directory_still_applies_after_a_device_forget() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-cloud".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    *backend.cloud_account.lock().expect("cloud account") =
        Some(crate::app_state::scenario::scenario_cloud_account());
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    assert_eq!(
        shell(&controller).cloud.directory.len(),
        1,
        "the account did not change, so its in-flight read must apply"
    );
}

fn quota_blocked_controller(retry_after_ms: Option<u32>) -> (AppController, i64) {
    let now = crate::app_state::scenario::scenario_by_id("conversation.idle-ready")
        .expect("scenario")
        .now_unix_ms;
    let behavior = crate::app_state::scenario::ScenarioBehavior {
        send_quota_blocked: true,
        quota_retry_after_ms: retry_after_ms,
        ..Default::default()
    };
    (
        scenario_controller_with_behavior("conversation.idle-ready", behavior),
        now,
    )
}

#[tokio::test]
async fn a_quota_blocked_send_fails_typed_keeps_the_draft_and_exposes_the_retry_time() {
    let (controller, now) = quota_blocked_controller(Some(90_000));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "hello world".to_owned(),
        })
        .await
        .expect("save draft");

    let error = controller
        .dispatch(AppAction::SendMessage {
            text: "hello world".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect_err("a quota block fails the submission");

    assert_eq!(error.code, ErrorCode::QuotaExhausted);
    assert!(error.retryable);
    let snapshot = conversation(&controller);
    assert_eq!(snapshot.draft.as_deref(), Some("hello world"));
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        Some("hello world".to_owned()),
        "the persisted draft survives so reopening does not lose the text"
    );
    assert_eq!(
        snapshot.quota,
        Some(QuotaState {
            retry_at_unix_ms: Some(u64::try_from(now).unwrap() + 90_000),
        })
    );
    assert_eq!(snapshot.command.status, AppCommandStatus::Rejected);
    assert_eq!(
        snapshot.command.error.as_ref().map(|error| error.code),
        Some(ErrorCode::QuotaExhausted)
    );
}

#[tokio::test]
async fn a_quota_block_without_a_hint_exposes_an_unknown_retry_time() {
    let (controller, _) = quota_blocked_controller(None);
    controller
        .dispatch(AppAction::SendMessage {
            text: "hello".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect_err("quota block");
    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.quota,
        Some(QuotaState {
            retry_at_unix_ms: None
        })
    );
    assert_eq!(snapshot.draft.as_deref(), Some("hello"));
}

#[tokio::test]
async fn a_quota_block_never_overwrites_a_newer_draft_and_other_failures_set_no_quota() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    controller
        .dispatch(AppAction::SendMessage {
            text: "fine".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect("send");
    assert_eq!(conversation(&controller).quota, None);

    let (controller, _) = quota_blocked_controller(Some(1_000));
    let session = SessionRef::new("host-local", "session-idle");
    let sending = controller.dispatch(AppAction::SendMessage {
        text: "first".to_owned(),
        delivery: AppDeliveryChoice::Send,
    });
    let error = sending.await.expect_err("quota block");
    assert_eq!(error.code, ErrorCode::QuotaExhausted);
    // The user edits the restored draft, then the block repeats: the newer
    // text must survive the second failure.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "newer text".to_owned(),
        })
        .await
        .expect("save newer draft");
    controller
        .dispatch(AppAction::SendMessage {
            text: "newer text".to_owned(),
            delivery: AppDeliveryChoice::Send,
        })
        .await
        .expect_err("quota block again");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("newer text")
    );
}

/// Seed one locally failed composer row and return its item id.
fn seed_failed_user_row(controller: &AppController, text: &str) -> String {
    let mut item_id = String::new();
    controller.update_state(|state| {
        let client_id = state
            .conversation
            .begin_send(text, 1, AppDeliveryChoice::Send);
        state
            .conversation
            .fail_send(&client_id, &AppError::from_code("unavailable"));
        item_id = client_id;
    });
    item_id
}

fn delivery_capabilities(modes: &[&str]) -> crate::api::SessionCapabilities {
    crate::api::SessionCapabilities {
        delivery_modes: modes.iter().map(|mode| (*mode).to_owned()).collect(),
        interrupt: true,
        ..crate::api::SessionCapabilities::default()
    }
}

#[tokio::test]
async fn a_running_queue_preference_resend_queues_and_discards_the_failed_row() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    assert!(conversation(&controller).running);
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("preference");
    assert_eq!(
        conversation(&controller).delivery.running,
        Some(AppDeliveryChoice::Queue)
    );

    let item_id = seed_failed_user_row(&controller, "retry me");
    assert!(conversation(&controller)
        .timeline
        .iter()
        .any(|item| item.item_id == item_id && item.state == ItemState::Failed));

    controller
        .dispatch(AppAction::ResendMessage {
            text: "retry me".to_owned(),
            item_id: Some(item_id.clone()),
        })
        .await
        .expect("resend");

    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.command.delivery,
        Some(AppDeliveryChoice::Queue),
        "a running Agent with the queue preference queues the resend"
    );
    assert!(
        !snapshot.timeline.iter().any(|item| item.item_id == item_id),
        "the accepted queued resend replaces the stale failed row"
    );
    assert!(
        snapshot
            .timeline
            .iter()
            .all(|item| item.state != ItemState::Failed),
        "no failed bubble survives an accepted resend"
    );
}

#[tokio::test]
async fn a_running_steer_preference_resend_steers_in_place() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Steer,
        })
        .await
        .expect("preference");
    assert_eq!(
        conversation(&controller).delivery.running,
        Some(AppDeliveryChoice::Steer)
    );

    let item_id = seed_failed_user_row(&controller, "retry me");
    controller
        .dispatch(AppAction::ResendMessage {
            text: "retry me".to_owned(),
            item_id: Some(item_id),
        })
        .await
        .expect("resend");

    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.command.delivery,
        Some(AppDeliveryChoice::Steer),
        "a running Agent with the steer preference steers the resend"
    );
    let retried: Vec<_> = snapshot
        .timeline
        .iter()
        .filter(|item| {
            item.blocks.iter().any(|block| {
                matches!(
                    &block.payload,
                    crate::app_state::snapshot::BlockPayload::Text { text } if text == "retry me"
                )
            })
        })
        .collect();
    assert_eq!(retried.len(), 1, "the failed bubble is retried in place");
    assert_eq!(retried[0].state, ItemState::Committed);
}

#[tokio::test]
async fn a_resend_preserves_the_failed_rows_exact_text_and_bubble() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let original = "  indented retry  ";
    let item_id = seed_failed_user_row(&controller, original);
    controller
        .dispatch(AppAction::ResendMessage {
            text: original.to_owned(),
            item_id: Some(item_id.clone()),
        })
        .await
        .expect("resend");

    let snapshot = conversation(&controller);
    let text_of = |item: &crate::app_state::snapshot::TimelineItem| {
        item.blocks.iter().find_map(|block| match &block.payload {
            crate::app_state::snapshot::BlockPayload::Text { text } => Some(text.clone()),
            _ => None,
        })
    };
    let retried: Vec<_> = snapshot
        .timeline
        .iter()
        .filter(|item| {
            item.role == ItemRole::User
                && text_of(item).is_some_and(|text| text.contains("indented retry"))
        })
        .collect();
    assert_eq!(
        retried.len(),
        1,
        "the failed bubble is retried in place, without a duplicate user row"
    );
    assert_eq!(retried[0].state, ItemState::Committed);
    assert_eq!(
        text_of(retried[0]).as_deref(),
        Some(original),
        "a resend must submit the failed row's text verbatim"
    );
    assert!(
        !snapshot
            .timeline
            .iter()
            .any(|item| item.item_id == item_id && item.state == ItemState::Failed),
        "the seeded failed bubble must be reused, not left behind"
    );
}

#[tokio::test]
async fn a_resend_falls_back_when_the_source_does_not_offer_the_preference() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    // The Host now only advertises the native queue while running.
    controller.update_state(|state| {
        state
            .conversation
            .apply_capabilities(Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN"])), true)
    });
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Steer,
        })
        .await
        .expect("preference");

    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.delivery.running,
        Some(AppDeliveryChoice::Queue),
        "the projection falls back to the projected default"
    );
    controller
        .dispatch(AppAction::ResendMessage {
            text: "fallback".to_owned(),
            item_id: None,
        })
        .await
        .expect("resend");
    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.command.delivery,
        Some(AppDeliveryChoice::Queue),
        "an unadvertised preference falls back to the projected default"
    );
}

#[tokio::test]
async fn an_idle_resend_uses_the_idle_send_rule() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    assert!(!conversation(&controller).running);
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("preference");
    assert_eq!(
        conversation(&controller).delivery.idle,
        Some(AppDeliveryChoice::Send)
    );
    controller
        .dispatch(AppAction::ResendMessage {
            text: "idle retry".to_owned(),
            item_id: None,
        })
        .await
        .expect("resend");
    assert_eq!(
        conversation(&controller).command.delivery,
        Some(AppDeliveryChoice::Send),
        "an idle resend starts a turn instead of queueing"
    );
}

#[tokio::test]
async fn a_rejected_queued_resend_keeps_the_failed_row() {
    let behavior = crate::app_state::scenario::ScenarioBehavior {
        send_rejected: true,
        ..Default::default()
    };
    let controller = scenario_controller_with_behavior("conversation.running-tools", behavior);
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("preference");
    let item_id = seed_failed_user_row(&controller, "retry me");
    controller
        .dispatch(AppAction::ResendMessage {
            text: "retry me".to_owned(),
            item_id: Some(item_id.clone()),
        })
        .await
        .expect("resend");

    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.command.status,
        AppCommandStatus::Rejected,
        "the Host rejected the queued resend"
    );
    assert!(
        snapshot
            .timeline
            .iter()
            .any(|item| item.item_id == item_id && item.state == ItemState::Failed),
        "a rejected resend must keep the only copy of the text"
    );
}

#[tokio::test]
async fn a_failed_queued_resend_restores_the_draft_without_losing_the_text() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Error;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller.update_state(|state| {
        state.conversation.apply_capabilities(
            Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN", "STEER"])),
            true,
        )
    });
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect("preference");
    backend.send_release.notify_one();

    let error = controller
        .dispatch(AppAction::ResendMessage {
            text: "retry me".to_owned(),
            item_id: None,
        })
        .await
        .expect_err("the send lane fails");
    assert_eq!(error.code, ErrorCode::Unavailable);
    let snapshot = conversation(&controller);
    assert_eq!(
        snapshot.command.delivery,
        Some(AppDeliveryChoice::Queue),
        "the resend used the running queue rule"
    );
    assert!(
        snapshot
            .timeline
            .iter()
            .all(|item| item.state != ItemState::Failed),
        "a queued submission never inserts an optimistic bubble"
    );
    assert_eq!(
        snapshot.draft.as_deref(),
        Some("retry me"),
        "the failed resend returns the text to the composer"
    );
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        Some("retry me".to_owned()),
        "the text is persisted so a reopen cannot lose it"
    );
}

#[tokio::test]
async fn a_failed_queued_explicit_send_restores_the_draft_without_losing_the_text() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Error;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller.update_state(|state| {
        state.conversation.apply_capabilities(
            Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN", "STEER"])),
            true,
        )
    });
    backend.send_release.notify_one();

    let error = controller
        .dispatch(AppAction::SendMessage {
            text: "queued draft".to_owned(),
            delivery: AppDeliveryChoice::Queue,
        })
        .await
        .expect_err("the send lane fails");
    assert_eq!(error.code, ErrorCode::Unavailable);
    let snapshot = conversation(&controller);
    assert!(
        snapshot
            .timeline
            .iter()
            .all(|item| item.state != ItemState::Failed),
        "a queued submission never inserts an optimistic bubble"
    );
    assert_eq!(
        snapshot.draft.as_deref(),
        Some("queued draft"),
        "the failed explicit queue send returns the text to the composer"
    );
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        Some("queued draft".to_owned()),
        "the text is persisted so a reopen cannot lose it"
    );
}

#[tokio::test]
async fn a_failed_resend_never_overwrites_an_existing_draft() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Error;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller.update_state(|state| {
        state
            .conversation
            .apply_capabilities(Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN"])), true)
    });
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "work in progress".to_owned(),
        })
        .await
        .expect("save draft");
    backend.send_release.notify_one();

    controller
        .dispatch(AppAction::ResendMessage {
            text: "retry me".to_owned(),
            item_id: None,
        })
        .await
        .expect_err("the send lane fails");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("work in progress"),
        "the user's draft wins over a failed resend's text"
    );
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        Some("work in progress".to_owned())
    );
}

#[tokio::test]
async fn a_resend_rejects_empty_text_without_creating_a_submission() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let before = conversation(&controller).timeline.len();
    let error = controller
        .dispatch(AppAction::ResendMessage {
            text: "   ".to_owned(),
            item_id: None,
        })
        .await
        .expect_err("empty resend");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    let snapshot = conversation(&controller);
    assert_eq!(snapshot.timeline.len(), before);
    assert_eq!(snapshot.command.status, AppCommandStatus::Idle);
}

#[tokio::test]
async fn set_default_running_delivery_updates_the_projection_and_survives_a_reopen() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    let session = SessionRef::new("host-local", "session-running");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    assert!(conversation(&controller).session.is_none());
    // Unscoped: the preference applies with no open conversation.
    controller
        .dispatch(AppAction::SetDefaultRunningDelivery {
            delivery: AppDeliveryChoice::Steer,
        })
        .await
        .expect("preference");
    assert_eq!(
        conversation(&controller).delivery.running,
        Some(AppDeliveryChoice::Queue),
        "a closed conversation advertises no steer mode from its source yet"
    );
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen");
    assert_eq!(
        conversation(&controller).delivery.running,
        Some(AppDeliveryChoice::Steer),
        "the instance preference survives close/open"
    );
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");
    controller
        .dispatch(AppAction::ReconnectConversation)
        .await
        .expect("reconnect");
    assert_eq!(
        conversation(&controller).delivery.running,
        Some(AppDeliveryChoice::Steer),
        "the instance preference survives pause and reconnect"
    );
}

#[tokio::test]
async fn cloud_sign_out_clears_cloud_hosts_and_reports_default_host_reset() {
    let mut backend = BarrierBackend::new();
    let account = crate::app_state::scenario::scenario_cloud_account();
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        service: "whalerein_cloud".to_owned(),
        default_host: Some("host-cloud".to_owned()),
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".to_owned(),
            display_name: "Cloud Host".to_owned(),
            online: true,
            ..Default::default()
        }],
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account),
            ..Default::default()
        },
        ..Default::default()
    });
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    let before = shell(&controller);
    assert_eq!(before.hosts.len(), 1);
    assert!(!before.hosts[0].paired_locally);
    assert!(before.hosts[0].in_cloud_directory);
    assert_eq!(before.default_host.as_deref(), Some("host-cloud"));

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");

    let after = shell(&controller);
    assert!(after.hosts.is_empty());
    assert!(after.default_host.is_none());
    assert_eq!(
        after.default_host_reset_reason.as_deref(),
        Some("account_changed")
    );
}

#[tokio::test]
async fn cloud_sign_out_keeps_local_host_connection_and_last_session() {
    let mut backend = BarrierBackend::new();
    let account = crate::app_state::scenario::scenario_cloud_account();
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        service: "standalone".to_owned(),
        default_host: Some("host-local".to_owned()),
        last_session: Some(crate::app_state::snapshot::LastSessionRef {
            host_id: "host-local".to_owned(),
            session_id: "session-local".to_owned(),
            title: "Local".to_owned(),
        }),
        hosts: vec![crate::api::HostInfo {
            host_id: "host-local".to_owned(),
            display_name: "Local Host".to_owned(),
            online: true,
            ..Default::default()
        }],
        connections: vec![crate::api::ConnectionSnapshot {
            host_id: "host-local".to_owned(),
            state: crate::api::ConnectionState::Connected,
            code: None,
            since_unix_ms: 1_700_000_000_000,
        }],
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account),
            ..Default::default()
        },
        ..Default::default()
    });
    let controller = AppController::new(Arc::new(backend));
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out");

    let after = shell(&controller);
    assert_eq!(after.hosts.len(), 1);
    assert_eq!(
        after.hosts[0].connection_state.as_deref(),
        Some("connected")
    );
    assert_eq!(
        after.last_session.as_ref().map(|s| s.session_id.as_str()),
        Some("session-local")
    );
    assert!(after.default_host_reset_reason.is_none());
}

#[tokio::test]
async fn open_conversation_immediately_resets_session_management_scope() {
    let (controller, _) = scenario_controller("management.model-picker");
    controller
        .dispatch(AppAction::LoadModelCatalog)
        .await
        .expect("load catalog");
    assert!(all(&controller).session_management.picker.is_some());

    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-local", "session-running"),
        })
        .await
        .expect("open different session");

    let management = all(&controller).session_management;
    assert_eq!(management.host_id, "host-local");
    assert_eq!(
        management.session.as_ref().map(|s| s.session_id.as_str()),
        Some("session-running")
    );
    assert!(
        management.session_model.is_none(),
        "switching sessions must not retain the previous session's model choice"
    );
    assert!(
        management.effective_model.is_none(),
        "switching sessions must not retain the previous session's effective model badge"
    );
}

#[tokio::test]
async fn resolving_approvals_and_questions_syncs_session_list_needs_confirmation() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    let row = |controller: &AppController| {
        all(controller)
            .session_list
            .rows
            .into_iter()
            .find(|row| row.session_id == session.session_id)
    };

    // The Host-known confirmation badge is synced from the observed approval
    // and question batch; the seeded scenario starts without a session-list
    // sync, so opening the conversation establishes it.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open session");
    wait_until(&controller, |controller| {
        let open = conversation(controller);
        !open.approvals.is_empty()
            && !open.questions.batches.is_empty()
            && row(controller).is_some_and(|row| row.status == SessionStatus::NeedsConfirmation)
    })
    .await;
    let open = conversation(&controller);
    assert!(
        !open.approvals.is_empty(),
        "fixture should start with a pending approval"
    );
    assert!(
        open.approvals.iter().all(|a| a.actionable),
        "pending approvals must be marked actionable by Core"
    );

    controller
        .dispatch(AppAction::Approve {
            approval_id: "approval-1".to_owned(),
        })
        .await
        .expect("approve");
    assert_eq!(
        row(&controller).expect("row after approve").status,
        SessionStatus::NeedsConfirmation,
        "the pending question still requires confirmation"
    );
    controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "q1".to_owned(),
                selected: vec!["Yes".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect("answer");

    let row = row(&controller).expect("open session row");
    assert_ne!(
        row.status,
        SessionStatus::NeedsConfirmation,
        "session list row should clear NeedsConfirmation after resolving approvals and questions"
    );
    assert!(conversation(&controller).approvals.is_empty());
    assert!(conversation(&controller).questions.batches.is_empty());
}

#[tokio::test]
async fn approval_conflict_refresh_clears_session_list_needs_confirmation() {
    let mut scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    scenario.questions.clear();
    let backend = Arc::new(ScenarioBackend::new_with_behavior(
        scenario.clone(),
        crate::app_state::scenario::ScenarioBehavior {
            approval_changed_once: true,
            approval_conflict_empty: true,
            ..Default::default()
        },
    ));
    let controller = AppController::with_parts(
        backend,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    let row = |controller: &AppController| {
        all(controller)
            .session_list
            .rows
            .into_iter()
            .find(|row| row.session_id == session.session_id)
    };
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open session");
    wait_until(&controller, |controller| {
        !conversation(controller).approvals.is_empty()
            && row(controller).is_some_and(|row| row.status == SessionStatus::NeedsConfirmation)
    })
    .await;

    let error = controller
        .dispatch(AppAction::Approve {
            approval_id: "approval-1".to_owned(),
        })
        .await
        .expect_err("approval changed elsewhere");
    assert_eq!(error.code, ErrorCode::Conflict);
    assert!(
        conversation(&controller).approvals.is_empty(),
        "bounded approval refresh must drop the stale approval"
    );
    assert_ne!(
        row(&controller).expect("row after conflict refresh").status,
        SessionStatus::NeedsConfirmation,
        "session list row must follow the refreshed approval state"
    );
}

#[tokio::test]
async fn a_rejected_approval_receipt_keeps_the_card_and_reports_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            approval_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    assert!(
        !conversation(&controller).approvals.is_empty(),
        "fixture should start with a pending approval"
    );

    let error = controller
        .dispatch(AppAction::Approve {
            approval_id: "approval-1".to_owned(),
        })
        .await
        .expect_err("a rejected approval command is not a resolved approval");

    assert_eq!(error.code, ErrorCode::HostRejected);
    let conversation = conversation(&controller);
    assert!(
        conversation
            .approvals
            .iter()
            .any(|approval| approval.approval_id == "approval-1"),
        "a rejected command must leave the approval actionable"
    );
    assert_eq!(
        conversation.command.status,
        crate::app_state::snapshot::AppCommandStatus::Rejected
    );
}

#[tokio::test]
async fn a_rejected_answer_receipt_keeps_the_question_and_reports_failure() {
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            question_command: Some(crate::api::OnlineStatus::Rejected),
            ..Default::default()
        },
    );
    assert!(
        !conversation(&controller).questions.batches.is_empty(),
        "fixture should start with an open question"
    );

    let error = controller
        .dispatch(AppAction::AnswerQuestions {
            batch_id: "batch-1".to_owned(),
            answers: vec![QuestionAnswerInput {
                id: "q1".to_owned(),
                selected: vec!["Yes".to_owned()],
                custom: None,
            }],
        })
        .await
        .expect_err("a rejected answer command is not a resolved question");

    assert_eq!(error.code, ErrorCode::HostRejected);
    let conversation = conversation(&controller);
    assert!(
        conversation
            .questions
            .batches
            .iter()
            .any(|batch| batch.batch_id == "batch-1"),
        "a rejected command must leave the question answerable"
    );
    assert_eq!(
        conversation.command.status,
        crate::app_state::snapshot::AppCommandStatus::Rejected
    );
}

#[tokio::test]
async fn opening_a_running_session_preserves_host_known_queued_prompts() {
    let mut scenario =
        crate::app_state::scenario::scenario_by_id("conversation.running-tools").expect("scenario");
    scenario
        .sessions
        .iter_mut()
        .find(|session| session.session_id == "session-running")
        .expect("running session")
        .queued_prompts = 2;
    scenario.queue.running = false;
    let backend = Arc::new(ScenarioBackend::new(scenario.clone()));
    let controller = AppController::with_parts(
        backend.clone(),
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.running-tools".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-running");
    let row = |controller: &AppController| {
        all(controller)
            .session_list
            .rows
            .into_iter()
            .find(|row| row.session_id == session.session_id)
    };
    assert_eq!(row(&controller).expect("seeded row").queued_prompts, 2);

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open running session");
    wait_until(&controller, |controller| {
        conversation(controller).status == LoadStatus::Ready && conversation(controller).running
    })
    .await;
    let opened = row(&controller).expect("row after open");
    assert_eq!(
        opened.queued_prompts, 2,
        "opening a session must not erase the Host-reported queue count before the queue loads"
    );
    assert_eq!(opened.status, SessionStatus::Running);

    // The Host ends the turn; the queued prompts are still known to the list.
    assert!(backend.push_view_update(
        &session.key(),
        ViewUpdate::State(SessionState {
            session: Some(session.key()),
            live_epoch: "scenario".to_owned(),
            revision: 2,
            history_head: String::new(),
            projection_id: "projection".to_owned(),
            run_phase: RunPhase::Idle,
            approvals: Vec::new(),
            approvals_loaded: true,
        }),
    ));
    wait_until(&controller, |controller| !conversation(controller).running).await;
    let idle = row(&controller).expect("row after idle");
    assert_eq!(idle.queued_prompts, 2);
    assert_eq!(idle.status, SessionStatus::Queued);

    // Loading the queue makes its count authoritative (the fixture queue is empty).
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");
    let loaded = row(&controller).expect("row after queue load");
    assert_eq!(loaded.queued_prompts, 0);
    assert_eq!(loaded.status, SessionStatus::Idle);
}

#[tokio::test]
async fn a_user_commit_before_the_send_receipt_still_settles_and_dispatches_the_deferred_interrupt()
{
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;

    // The user taps stop while the send receipt is still in flight. The
    // interrupt is deferred until the accepted submission receipt arrives.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the deferred interrupt must wait for the send receipt"
    );

    // The Host commits the user message on the reliable event lane before the
    // send receipt reaches the controller on the command lane.
    controller.shared.apply_event(
        generation,
        crate::api::SessionEvent {
            session: session.key(),
            observation_id: "obs".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload: crate::api::SessionEventPayload::Conversation(ViewUpdate::Message {
                message: crate::conversation::ConversationMessage {
                    message_id: "msg-session-1".into(),
                    role: crate::conversation::MessageRole::User,
                    blocks: vec![crate::conversation::ContentBlock {
                        block_id: "msg-session-1:b".into(),
                        content: Some(crate::conversation::content_block::Content::Text(
                            crate::conversation::content_block::TextContent {
                                text: "in flight".into(),
                            },
                        )),
                    }],
                    authored_at_unix_ms: 10,
                    delivery_id: None,
                },
                origin: None,
                preview_prefix: None,
            }),
        },
    );
    assert!(
        conversation(&controller)
            .timeline
            .iter()
            .any(|item| item.item_id == "msg-session-1" && item.state == ItemState::Committed),
        "the live commit must reconcile the optimistic bubble"
    );

    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    let conv = conversation(&controller);
    assert_eq!(
        conv.command.status,
        AppCommandStatus::Settled,
        "the accepted receipt must settle the command after an earlier live commit"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the deferred stop must be dispatched once the receipt is accepted"
    );
}

fn queue_with_item(text: &str) -> crate::api::PendingQueue {
    queue_with_items(&[text])
}

fn queue_with_items(texts: &[&str]) -> crate::api::PendingQueue {
    crate::api::PendingQueue {
        session_id: "session-1".into(),
        available: true,
        running: false,
        items: texts
            .iter()
            .map(|text| crate::api::PendingQueueItem {
                item_id: format!("item-{text}"),
                placement: "QUEUE_PLACEMENT_BACK".into(),
                delivery_id: None,
                blocks: vec![crate::api::PendingQueueBlock::Text {
                    text: (*text).to_owned(),
                }],
                actions: Vec::new(),
            })
            .collect(),
    }
}

#[tokio::test]
async fn an_older_slow_queue_refresh_cannot_overwrite_a_newer_refresh() {
    let old_entered = Arc::new(tokio::sync::Notify::new());
    let old_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.queue_entered = Some(Arc::clone(&old_entered));
    backend.queue_release = Some(Arc::clone(&old_release));
    backend
        .queue_results
        .lock()
        .expect("queue results")
        .extend([Ok(queue_with_item("old")), Ok(queue_with_item("new"))]);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    // The first refresh is slow: its Host response is still in flight when a
    // newer refresh completes.
    let slow = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move { controller.dispatch(AppAction::RefreshQueue).await })
    };
    old_entered.notified().await;
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("newer refresh");
    let newer = conversation(&controller).queue.expect("newer queue");
    assert_eq!(newer.items[0].text, "new");

    // The stale response arrives after the newer one was applied.
    old_release.notify_one();
    slow.await
        .expect("join slow refresh")
        .expect("slow refresh");

    let settled = conversation(&controller);
    assert_eq!(settled.queue_status, LoadStatus::Ready);
    assert_eq!(
        settled.queue.expect("queue").items[0].text,
        "new",
        "a stale slow queue refresh must not overwrite the newer queue state"
    );
}

#[tokio::test]
async fn a_successful_queue_mutation_is_not_reported_as_a_failed_follow_up_read() {
    let backend = BarrierBackend::new();
    backend
        .queue_results
        .lock()
        .expect("queue results")
        .extend([
            Ok(queue_with_items(&["remove-me", "keep-me"])),
            Err(crate::api::CoreError::Unavailable(
                "queue read failed".into(),
            )),
        ]);
    let controller = Arc::new(AppController::new(Arc::new(backend)));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");

    controller
        .dispatch(AppAction::QueueAction {
            item_id: "item-remove-me".to_owned(),
            action: QueueItemAction::Remove,
            text: None,
        })
        .await
        .expect(
            "the Host accepted the removal; a failed follow-up read must not report it as a failure",
        );
}

#[tokio::test]
async fn removing_a_queued_item_projects_immediately_and_a_failed_reload_keeps_it_removed() {
    let mutate_entered = Arc::new(tokio::sync::Notify::new());
    let mutate_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.mutate_entered = Some(Arc::clone(&mutate_entered));
    backend.mutate_release = Some(Arc::clone(&mutate_release));
    backend
        .queue_results
        .lock()
        .expect("queue results")
        .extend([
            Ok(queue_with_items(&["remove-me", "keep-me"])),
            Err(crate::api::CoreError::Unavailable(
                "queue read failed".into(),
            )),
        ]);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");
    assert_eq!(
        conversation(&controller).queue.expect("queue").items.len(),
        2
    );

    let remove = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::QueueAction {
                    item_id: "item-remove-me".to_owned(),
                    action: QueueItemAction::Remove,
                    text: None,
                })
                .await
        })
    };
    mutate_entered.notified().await;
    let projected = conversation(&controller)
        .queue
        .expect("queue while the mutation is in flight");
    assert_eq!(
        projected
            .items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>(),
        ["item-keep-me"],
        "removing a queued row must project before the Host round trip completes"
    );

    mutate_release.notify_one();
    remove.await.expect("join remove").expect(
        "a successful removal must not be reported as a failure when the follow-up read fails",
    );

    assert_eq!(
        backend
            .mutate_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let settled = conversation(&controller);
    assert_eq!(
        settled
            .queue
            .expect("queue after the failed reload")
            .items
            .iter()
            .map(|item| item.item_id.as_str())
            .collect::<Vec<_>>(),
        ["item-keep-me"],
        "a failed follow-up read must keep the authoritative removal instead of resurrecting the row"
    );
}

#[tokio::test]
async fn a_recovered_send_receipt_still_dispatches_the_deferred_interrupt() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: crate::api::SessionKey {
            host_id: "host".to_owned(),
            session_id: "session-1".to_owned(),
        },
        reply: None,
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-recovered".to_owned(),
            command_id: "cmd-recovered".to_owned(),
            status: crate::api::OnlineStatus::Succeeded,
            message_id: Some("msg-session-1".to_owned()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: None,
    });
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;

    // The user taps stop while the send receipt is still in flight. The
    // interrupt is deferred until the accepted submission receipt arrives.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the deferred interrupt must wait for the send receipt"
    );

    // The command lane loses the receipt, so the send becomes uncertain.
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an uncertain send has not been accepted yet"
    );

    let operation_id = conversation(&controller)
        .timeline
        .iter()
        .find_map(|item| item.operation_id.clone())
        .expect("optimistic send operation identity");

    // The user asks the shell to check the uncertain send. Recovery proves the
    // Host accepted it, so the stop the user already requested must now reach
    // the Host exactly once.
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id,
            follow: true,
        })
        .await
        .expect("recover retained send");

    let conv = conversation(&controller);
    assert_eq!(
        conv.command.status,
        AppCommandStatus::Settled,
        "the recovered accepted receipt must settle the command"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the deferred stop must be dispatched once recovery proves the receipt"
    );
}

#[tokio::test]
async fn a_live_commit_after_an_uncertain_send_still_dispatches_the_deferred_interrupt() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;

    // The user taps stop while the send receipt is still in flight.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the deferred interrupt must wait for the send receipt"
    );

    // The command lane loses the receipt first; the accepted send is then
    // proven only by the user message committing on the live event lane.
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    commit_user_message(&controller, &session, generation, "in flight");
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    assert!(
        conversation(&controller)
            .timeline
            .iter()
            .any(|item| item.item_id == "msg-session-1" && item.state == ItemState::Committed),
        "the live commit must reconcile the optimistic bubble"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the deferred stop must be dispatched once the live commit proves the receipt"
    );
}

#[tokio::test]
async fn a_deferred_stop_targets_its_own_conversation_after_a_switch() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");

    // The user opens another conversation while the send receipt is being
    // published, before the deferred stop is dispatched.
    let switched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switcher = Arc::clone(&controller);
    let flag = Arc::clone(&switched);
    let target = session_b.clone();
    let _subscription = controller.subscribe(Arc::new(move |_event| {
        if flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        switcher
            .shared
            .update(|state| state.conversation.open(&target));
    }));

    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "the deferred stop must target the conversation it was requested for"
    );
}

#[tokio::test]
async fn a_converged_deferred_stop_targets_its_own_conversation_after_a_switch() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    // The Host commits the user message while the command lane is still in
    // flight; the receipt is then lost and only convergence can settle it.
    commit_user_message(&controller, &session_a, generation, "in flight");

    let switched = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let switcher = Arc::clone(&controller);
    let flag = Arc::clone(&switched);
    let target = session_b.clone();
    let _subscription = controller.subscribe(Arc::new(move |_event| {
        if flag.swap(true, std::sync::atomic::Ordering::SeqCst) {
            return;
        }
        switcher
            .shared
            .update(|state| state.conversation.open(&target));
    }));

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("a live-committed send converges instead of failing");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "a converged deferred stop must target the conversation it was requested for"
    );
}

#[tokio::test]
async fn a_live_committed_send_that_fails_after_a_switch_dispatches_the_carried_stop() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");

    // The live event lane commits the user message while the command lane is
    // still in flight, so the deferred stop is not yet claimable (the receipt
    // is still outstanding). The user then opens another conversation before
    // the command lane answers.
    commit_user_message(&controller, &session_a, generation, "in flight");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");

    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "a live-committed send whose command lane fails after a switch must still dispatch the carried stop"
    );
}

#[tokio::test]
async fn a_committed_reply_proof_dispatches_the_deferred_stop_while_the_receipt_stays_unknown() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let session = SessionRef::new("host", "session-1");
    let recovery_session = session.key();
    let reply_reference = crate::history::MessageReference::new(
        recovery_session.clone(),
        "msg-session-1",
        "locator",
        "projection",
    )
    .expect("reply reference");
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: recovery_session,
        reply: Some(crate::api::SendReply::Committed {
            reference: reply_reference,
        }),
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-unknown".to_owned(),
            command_id: "cmd-unknown".to_owned(),
            status: crate::api::OnlineStatus::Unknown,
            message_id: Some("msg-session-1".to_owned()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: Some(AppError::new(ErrorCode::Timeout)),
    });
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "an uncertain send has not been accepted yet"
    );

    let operation_id = conversation(&controller)
        .timeline
        .iter()
        .find_map(|item| item.operation_id.clone())
        .expect("optimistic send operation identity");
    let retained_operation_id = operation_id.clone();
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id,
            follow: true,
        })
        .await
        .expect("recover retained send");

    let conv = conversation(&controller);
    // The deferred interrupt's terminal receipt owns the command banner after
    // it completes. The send's read failure stays attached to the shell's
    // retained-operation projection instead of the banner.
    assert_eq!(
        conv.command.status,
        AppCommandStatus::Settled,
        "the deferred stop settles the command banner"
    );
    assert!(
        conv.timeline
            .iter()
            .any(|item| { item.item_id == "msg-session-1" && item.state == ItemState::Committed }),
        "the recovered receipt must reconcile the optimistic send bubble"
    );
    let retained = shell(&controller)
        .retained_operations
        .into_iter()
        .find(|operation| operation.operation_id == retained_operation_id)
        .expect("retained send operation");
    assert!(
        matches!(
            retained.reply,
            Some(crate::app_state::snapshot::AppSendReply::Committed { .. })
        ),
        "the committed reply stays attached to the retained operation"
    );
    assert_eq!(
        retained.read_error.as_ref().map(|error| error.code),
        Some(ErrorCode::Timeout),
        "the read failure stays visible on the retained operation, separate from the confirmation"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-1"],
        "a recovered committed reply must dispatch the deferred stop once"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn a_recovered_committed_reply_dispatches_a_carried_stop_while_another_conversation_is_open()
{
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    let recovery_session = session_a.key();
    let reply_reference = crate::history::MessageReference::new(
        recovery_session.clone(),
        "msg-session-a",
        "locator",
        "projection",
    )
    .expect("reply reference");
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: recovery_session,
        reply: Some(crate::api::SendReply::Committed {
            reference: reply_reference,
        }),
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-unknown".to_owned(),
            command_id: "cmd-unknown".to_owned(),
            status: crate::api::OnlineStatus::Unknown,
            message_id: Some("msg-session-a".to_owned()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: Some(AppError::new(ErrorCode::Timeout)),
    });
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    let operation_id = conversation(&controller)
        .timeline
        .iter()
        .find_map(|item| item.operation_id.clone())
        .expect("optimistic send operation identity");

    // The stop is still armed on the uncertain send when the user opens
    // another conversation, which moves it into the carried set.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );

    // Recovery now proves the send committed while a different conversation
    // is open. The carried stop still targets its submitting conversation.
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id,
            follow: true,
        })
        .await
        .expect("recover retained send");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "a recovered proof must dispatch the stop to the submitting conversation, not the newly open one"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        conversation(&controller).session,
        Some(session_b),
        "the open conversation must stay put"
    );
}

#[tokio::test]
async fn a_deferred_stop_survives_a_switch_before_the_send_receipt() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");

    // The user opens another conversation while the send receipt is still in
    // flight. The stop stays armed for the conversation that requested it.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "the deferred stop must still reach the submitting conversation after a switch"
    );
}

#[tokio::test]
async fn a_deferred_stop_survives_a_switch_back_before_the_send_receipt() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");

    // Switching away and back reopens the submitting conversation, which
    // resets its transient send rows before the receipt arrives.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "the deferred stop must still reach the submitting conversation after a round trip"
    );
}

#[tokio::test]
async fn manual_stop_in_reopened_session_prevents_duplicate_carried_interrupt() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    // Manual Stop in the reopened session dispatches immediately and must
    // consume session A's carried stop so the old send receipt does not fire a
    // second interrupt.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("manual interrupt");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");

    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "old send receipt must not fire a duplicate interrupt after manual Stop in reopened session"
    );
}

#[tokio::test]
async fn carried_stop_on_reopened_session_shows_submitted_and_interrupting_while_inflight() {
    let mut backend = BarrierBackend::new();
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");

    backend.send_release.notify_one();
    interrupt_entered.notified().await;

    let inflight = conversation(&controller);
    assert_eq!(
        inflight.command.status,
        AppCommandStatus::Submitted,
        "carried stop claimed on reopened session must show Submitted"
    );
    assert!(
        inflight.composer.interrupting,
        "carried stop claimed on reopened session must set interrupting"
    );

    // Tapping Stop while the carried interrupt is already in flight must be a
    // no-op instead of dispatching a second interrupt.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("duplicate interrupt ignored");

    interrupt_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    let settled = conversation(&controller);
    assert_eq!(settled.command.status, AppCommandStatus::Settled);
    assert!(!settled.composer.interrupting);
}

#[tokio::test]
async fn reopened_session_live_commit_converges_and_dispatches_carried_stop_on_send_timeout() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    // The live commit arrives on the reopened session while the send RPC is
    // still in flight, then the send RPC times out.
    commit_user_message(&controller, &session_a, reopened_generation, "in flight");
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("live commit converges timed-out send on reopened session");

    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "reopened live-commit convergence must claim and dispatch the carried stop"
    );
}

/// A live commit on a reopened conversation is proof of the submission on its
/// own. The deferred stop must dispatch immediately instead of waiting for a
/// command lane that may be delayed or never settle.
#[tokio::test]
async fn a_reopened_live_commit_dispatches_its_carried_stop_before_the_command_lane_settles() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    // The live commit arrives while the send RPC is still held.
    commit_user_message(&controller, &session_a, reopened_generation, "in flight");
    let inflight = conversation(&controller);
    assert!(
        inflight.composer.interrupting,
        "a live commit on the reopened conversation must claim the carried stop without waiting for the command lane"
    );
    assert_eq!(inflight.command.status, AppCommandStatus::Submitted);

    interrupt_entered.notified().await;
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "the reopened live-commit proof must dispatch the stop to its own session"
    );

    // The command lane settling with a timeout after that proof must converge
    // instead of surfacing a failed send or dispatching a second interrupt.
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("a live-committed send converges when the command lane times out");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a settled command lane must not dispatch the stop twice"
    );
    interrupt_release.notify_one();
}

/// Once the reopened live-commit proof dispatched the carried stop, a later
/// switch and command-lane failure must still converge that proof without a
/// second interrupt or a reported send failure.
#[tokio::test]
async fn a_dispatched_reopened_live_commit_stop_converges_after_a_second_switch() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    commit_user_message(&controller, &session_a, reopened_generation, "in flight");
    assert!(
        conversation(&controller).composer.interrupting,
        "the reopened live commit must dispatch the carried stop"
    );
    interrupt_entered.notified().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to b");

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("an already-dispatched live-commit proof still converges after a switch");
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"],
        "the stop must target the submitting session exactly once"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    interrupt_release.notify_one();
}

/// A follow-up recovery that is not itself proof must not discard the live
/// commit proof retained after the reopened stop already dispatched, otherwise
/// the submitting command lane's later failure would surface a failed send.
#[tokio::test]
async fn a_non_proving_recovery_keeps_the_dispatched_reopened_live_commit_proof() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: crate::api::SessionKey {
            host_id: "host".to_owned(),
            session_id: "session-a".to_owned(),
        },
        reply: None,
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-unknown".to_owned(),
            command_id: "cmd-unknown".to_owned(),
            status: crate::api::OnlineStatus::Unknown,
            message_id: None,
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: None,
    });
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    let operation_id = conversation(&controller)
        .command
        .request_id
        .clone()
        .expect("send operation identity");
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    commit_user_message(&controller, &session_a, reopened_generation, "in flight");
    assert!(
        conversation(&controller).composer.interrupting,
        "the reopened live commit must dispatch the carried stop"
    );
    interrupt_entered.notified().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to b");

    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id,
            follow: true,
        })
        .await
        .expect("non-proving recovery");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a non-proving recovery must not dispatch another interrupt"
    );

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("the retained live-commit proof must still converge the send");
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );
    interrupt_release.notify_one();
}

/// A live commit for A that arrives while B is current is dropped from the UI
/// timeline, but it still proves A's in-flight send. Reopening A must dispatch
/// the carried stop from that session-scoped proof, and a later history
/// snapshot must not dispatch a duplicate.
#[tokio::test]
async fn a_live_commit_while_another_conversation_is_current_proves_the_carried_stop_on_reopen() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let a_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");

    // A's commit event reaches the controller while B is current.
    commit_user_message(&controller, &session_a, a_generation, "in flight");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();
    assert!(
        conversation(&controller).composer.interrupting,
        "reopening the submitting conversation must dispatch the stop proved by its session-scoped live commit"
    );
    interrupt_entered.notified().await;
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );

    // A history snapshot carrying the same committed message must neither
    // discard the proof nor dispatch a second interrupt.
    controller.shared.apply_event(
        reopened_generation,
        history_snapshot_event(
            &session_a,
            vec![committed_user_message("msg-session-1", "in flight")],
        ),
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the reopened baseline must not dispatch a second stop"
    );

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("the session-scoped commit proof must converge the timed-out send");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    interrupt_release.notify_one();
}

/// When the committing live event was lost while another conversation was
/// current, reopening A and applying the authoritative history snapshot that
/// contains the committed user message is the proof that claims the stop.
#[tokio::test]
async fn a_reopened_history_snapshot_reconciles_a_carried_stop_whose_live_event_was_lost() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();
    assert!(
        !conversation(&controller).composer.interrupting,
        "without a recorded proof the carried stop must wait for the reopened baseline"
    );

    controller.shared.apply_event(
        reopened_generation,
        history_snapshot_event(
            &session_a,
            vec![committed_user_message("msg-session-1", "in flight")],
        ),
    );
    assert!(
        conversation(&controller).composer.interrupting,
        "the reopened history snapshot must prove and dispatch the carried stop"
    );
    interrupt_entered.notified().await;
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("the snapshot proof must converge the timed-out send");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    interrupt_release.notify_one();
}

/// The cached baseline used for the immediate open paint is also proof when it
/// contains the committed user message of a carried stop.
#[tokio::test]
async fn a_reopened_cached_history_reconciles_a_carried_stop_whose_live_event_was_lost() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");

    *backend.cached_history.lock().expect("cached history") =
        Some(vec![committed_user_message("msg-session-1", "in flight")]);
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    assert!(
        conversation(&controller).composer.interrupting,
        "a reopened cached baseline containing the committed message must prove and dispatch the carried stop"
    );
    interrupt_entered.notified().await;
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("the cached baseline proof must converge the timed-out send");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    interrupt_release.notify_one();
}

#[tokio::test]
async fn a_deferred_stop_is_dropped_when_the_send_fails_after_a_switch() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Error;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");

    assert!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .is_empty(),
        "a send that never reached admission must not dispatch a stop after a switch"
    );
}

#[tokio::test]
async fn a_claimed_deferred_stop_publishes_the_receipt_status_before_interrupting() {
    let mut backend = BarrierBackend::new();
    let interrupt_entered = Arc::new(tokio::sync::Notify::new());
    let interrupt_release = Arc::new(tokio::sync::Notify::new());
    backend.interrupt_entered = Some(Arc::clone(&interrupt_entered));
    backend.interrupt_release = Some(Arc::clone(&interrupt_release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    let deltas = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = Arc::clone(&deltas);
    let _subscription = controller.subscribe(Arc::new(move |event: AppEvent| {
        if let AppEvent::Delta(delta) = event {
            recorded.lock().expect("deltas").push(delta);
        }
    }));
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    backend.send_release.notify_one();
    interrupt_entered.notified().await;

    // The receipt settlement delta must carry the receipt status even when the
    // deferred stop was claimed in the same transition.
    let statuses: Vec<AppCommandStatus> = deltas
        .lock()
        .expect("deltas")
        .iter()
        .filter_map(|delta| match delta {
            LiveDelta::CommandSettled { status, .. } => Some(*status),
            _ => None,
        })
        .collect();
    assert_eq!(
        statuses,
        vec![AppCommandStatus::Settled],
        "the receipt settlement delta must keep the receipt status"
    );
    // While the interrupt RPC is in flight the command banner is Submitted
    // and the claimed stop is visible.
    let inflight = conversation(&controller);
    assert_eq!(
        inflight.command.status,
        AppCommandStatus::Submitted,
        "the claimed stop keeps the banner submitted while its RPC is in flight"
    );
    assert!(
        inflight.composer.interrupting,
        "the claimed stop must be visible while its RPC is in flight"
    );

    interrupt_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
    let settled = conversation(&controller);
    assert_eq!(settled.command.status, AppCommandStatus::Settled);
    assert!(!settled.composer.interrupting);
}

#[tokio::test]
async fn a_live_commit_and_a_recovered_receipt_dispatch_one_deferred_interrupt() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: crate::api::SessionKey {
            host_id: "host".to_owned(),
            session_id: "session-1".to_owned(),
        },
        reply: None,
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-recovered".to_owned(),
            command_id: "cmd-recovered".to_owned(),
            status: crate::api::OnlineStatus::Succeeded,
            message_id: Some("msg-session-1".to_owned()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: None,
    });
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);

    let operation_id = conversation(&controller)
        .timeline
        .iter()
        .find_map(|item| item.operation_id.clone())
        .expect("uncertain send operation identity");

    // The live commit proves the send and schedules the deferred stop; the
    // recovery path proves the same send again before that stop is claimed.
    commit_user_message(&controller, &session, generation, "in flight");
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id,
            follow: true,
        })
        .await
        .expect("recover retained send");
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "two proofs of the same deferred stop must dispatch one interrupt RPC"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-1"]
    );
}

fn commit_user_message(
    controller: &AppController,
    session: &SessionRef,
    generation: u64,
    text: &str,
) {
    controller.shared.apply_event(
        generation,
        crate::api::SessionEvent {
            session: session.key(),
            observation_id: "obs".into(),
            generation: 1,
            delivery: None,
            preview_range: None,
            payload: crate::api::SessionEventPayload::Conversation(ViewUpdate::Message {
                message: crate::conversation::ConversationMessage {
                    message_id: "msg-session-1".into(),
                    role: crate::conversation::MessageRole::User,
                    blocks: vec![crate::conversation::ContentBlock {
                        block_id: "msg-session-1:b".into(),
                        content: Some(crate::conversation::content_block::Content::Text(
                            crate::conversation::content_block::TextContent {
                                text: text.to_owned(),
                            },
                        )),
                    }],
                    authored_at_unix_ms: 10,
                    delivery_id: None,
                },
                origin: None,
                preview_prefix: None,
            }),
        },
    );
}

fn committed_user_message(
    message_id: &str,
    text: &str,
) -> crate::conversation::ConversationMessage {
    crate::conversation::ConversationMessage {
        message_id: message_id.into(),
        role: crate::conversation::MessageRole::User,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{message_id}:b"),
            content: Some(crate::conversation::content_block::Content::Text(
                crate::conversation::content_block::TextContent {
                    text: text.to_owned(),
                },
            )),
        }],
        authored_at_unix_ms: 10,
        delivery_id: None,
    }
}

fn history_snapshot_event(
    session: &SessionRef,
    messages: Vec<crate::conversation::ConversationMessage>,
) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::HistorySnapshot(crate::api::HistorySnapshot {
            page: crate::history::HistoryPage {
                source: crate::history::HistorySource::Online,
                projection: "projection-1".into(),
                complete: false,
                messages,
                activities: Vec::new(),
                continuation: None,
            },
            continuity: crate::api::HistoryContinuity::Replacement,
        }),
    }
}

async fn failed_send_after_live_commit_converges(failure: SendFailure) {
    let mut backend = BarrierBackend::new();
    backend.send_failure = failure;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();

    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "the deferred interrupt must wait for the send outcome"
    );

    // The Host commits the user message on the reliable event lane before the
    // command lane reports that its own reply failed.
    commit_user_message(&controller, &session, generation, "in flight");
    assert!(
        conversation(&controller)
            .timeline
            .iter()
            .any(|item| item.item_id == "msg-session-1" && item.state == ItemState::Committed),
        "the live commit must reconcile the optimistic bubble"
    );

    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("a live-committed send must converge to settled instead of failing");

    let conv = conversation(&controller);
    assert_eq!(
        conv.command.status,
        AppCommandStatus::Settled,
        "a failed command-lane reply must not strand a live-committed send in Submitted"
    );
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the deferred stop must be dispatched once the live commit proves the send"
    );
}

#[tokio::test]
async fn a_send_error_after_live_commit_still_settles_and_dispatches_the_deferred_interrupt() {
    failed_send_after_live_commit_converges(SendFailure::Error).await;
}

#[tokio::test]
async fn a_send_timeout_after_live_commit_still_settles_and_dispatches_the_deferred_interrupt() {
    failed_send_after_live_commit_converges(SendFailure::Timeout).await;
}

#[tokio::test]
async fn a_late_cloud_directory_cannot_cross_into_another_accounts_pending_sign_out_review() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let account_a = crate::app_state::scenario::scenario_cloud_account();
    let mut account_b = crate::app_state::scenario::scenario_cloud_account();
    account_b.account_id = "account-b".into();
    account_b.workspace_id = "workspace-b".into();
    let mut backend = BarrierBackend::new();
    backend.cloud_dir_entered = Some(Arc::clone(&entered));
    backend.cloud_dir_release = Some(Arc::clone(&release));
    backend.cloud_sign_out_confirmed = false;
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-old".into(),
        display_name: "Old Host".into(),
        agent_count: 1,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".into(),
        observation: "observed".into(),
        enrollment_state: "enrolled".into(),
        pairing_eligible: false,
        device_access: "granted".into(),
        access: crate::app_state::snapshot::CloudHostAccess::Authorized { online: true },

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }]);
    *backend.cloud_account.lock().expect("cloud account") = Some(account_a);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in account a");
    let directory = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDirectory).await })
    };
    entered.notified().await;

    // Account A signs out with the remote confirmation still pending, then
    // account B signs in and also signs out with its confirmation pending.
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out account a");
    *backend.cloud_account.lock().expect("cloud account") = Some(account_b);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=b&state=c".into(),
        })
        .await
        .expect("sign in account b");
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign out account b");
    let reviewing_b = shell(&controller).cloud;
    assert!(reviewing_b.account.is_none());
    assert!(reviewing_b.logout_pending);
    assert!(reviewing_b.directory.is_empty());

    release.notify_one();
    directory
        .await
        .expect("directory task")
        .expect("directory result");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.directory.is_empty(),
        "a directory read from account A must not populate account B's pending sign-out review"
    );
}

fn cached_session_summary(session_id: &str, agent_id: &str) -> crate::api::SessionSummary {
    let mut summary = crate::api::SessionSummary::from(whalerein_proto::SessionSummary {
        session_id: session_id.to_owned(),
        title: session_id.to_owned(),
        ..Default::default()
    });
    summary.instance_id = agent_id.to_owned();
    summary
}

fn cached_provider_catalog(provider: &str) -> crate::api::ModelCatalog {
    crate::api::ModelCatalog {
        default_selection: None,
        groups: vec![crate::api::ModelProvider {
            id: provider.to_owned(),
            name: provider.to_owned(),
            models: Vec::new(),
        }],
        failures: Vec::new(),
        effect_scope: "session".into(),
        complete: true,
    }
}

fn seed_backend_agent_mapping(
    backend: &BarrierBackend,
    host_id: &str,
    session_id: &str,
    agent_id: &str,
) {
    backend
        .cached_session_agents
        .lock()
        .expect("cached session agents")
        .insert(
            (host_id.to_owned(), session_id.to_owned()),
            agent_id.to_owned(),
        );
}

fn seed_backend_model_catalog(
    backend: &BarrierBackend,
    host_id: &str,
    agent_id: &str,
    provider: &str,
) {
    backend
        .cached_model_catalogs
        .lock()
        .expect("cached model catalogs")
        .insert(
            (host_id.to_owned(), agent_id.to_owned()),
            cached_provider_catalog(provider),
        );
}

fn open_active_session(controller: &AppController, session: &SessionRef) {
    controller.shared.update(|state| {
        state.conversation.open(session);
        state
            .session_management
            .set_scope(&session.host_id, Some(&session.session_id));
    });
}

#[tokio::test]
async fn offline_cached_list_open_hydrates_cached_catalog_without_live_host() {
    let mut backend = BarrierBackend::new();
    backend.cached_session_rows = Some(vec![cached_session_summary("session-cached", "agent-a")]);
    backend.session_page_offline = true;
    backend.catalog_offline = true;
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-provider");
    // Deliberately leave cached_session_agents empty: the memo must be fed
    // from the cached session-list rows, as a read-only/scenario backend would.
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);

    let error = controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-1".into(),
        })
        .await
        .expect_err("offline page load must fail after painting cached rows");
    assert_eq!(error.code, ErrorCode::HostOffline);
    assert!(all(&controller)
        .session_list
        .rows
        .iter()
        .any(|row| row.session_id == "session-cached"));

    let session = SessionRef::new("host-1", "session-cached");
    open_active_session(&controller, &session);
    assert!(all(&controller).session_management.catalog.is_none());
    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await;

    let management = all(&controller).session_management;
    assert_eq!(
        management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-provider"),
        "the cached-list Agent memo must let seed_agent_catalog apply to the active scope"
    );
    assert_eq!(management.catalog_status, LoadStatus::Ready);
}

#[tokio::test]
async fn deep_link_cold_start_hydrates_cached_catalog_from_persisted_agent_mapping() {
    let mut backend = BarrierBackend::new();
    backend.catalog_offline = true;
    seed_backend_agent_mapping(&backend, "host-1", "session-deep", "agent-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-provider");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);
    let session = SessionRef::new("host-1", "session-deep");
    open_active_session(&controller, &session);
    assert!(
        all(&controller).session_management.catalog.is_none(),
        "a cold deep link has no session list to populate the memo"
    );

    // The live Host is unavailable; the authoritative persisted mapping must
    // still resolve the Agent so the per-Agent cached catalog is seeded.
    let _ = controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: session.clone(),
        })
        .await;
    let management = all(&controller).session_management;
    assert_eq!(
        management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-provider")
    );
}

#[tokio::test]
async fn agent_reassignment_uses_new_mapping_and_does_not_serve_old_catalog() {
    let mut backend = BarrierBackend::new();
    backend.catalog_offline = true;
    seed_backend_agent_mapping(&backend, "host-1", "session-reassigned", "agent-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-b", "cached-b");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-reassigned");
    open_active_session(&controller, &session);

    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await;
    assert_eq!(
        all(&controller)
            .session_management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-a")
    );

    // The session is reassigned to Agent B while the in-memory memo still says
    // A. The persisted cache mapping must win and the stale A catalog dropped.
    seed_backend_agent_mapping(&backend, "host-1", "session-reassigned", "agent-b");
    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await;
    let management = all(&controller).session_management;
    assert_eq!(
        management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-b"),
        "the new Agent mapping must replace the stale session catalog"
    );
    assert_eq!(management.catalog_status, LoadStatus::Ready);
}

#[tokio::test]
async fn same_agent_sessions_share_the_cached_catalog() {
    let mut backend = BarrierBackend::new();
    backend.catalog_offline = true;
    seed_backend_agent_mapping(&backend, "host-1", "session-one", "agent-a");
    seed_backend_agent_mapping(&backend, "host-1", "session-two", "agent-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-provider");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);
    let one = SessionRef::new("host-1", "session-one");
    open_active_session(&controller, &one);
    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: one.clone(),
        })
        .await;
    assert_eq!(
        all(&controller)
            .session_management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-provider")
    );

    // A second session of the same Agent resolves through its memo and reuses
    // the same per-Agent catalog rather than inventing a per-session identity.
    let two = SessionRef::new("host-1", "session-two");
    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: two.clone(),
        })
        .await;
    let inspection = all(&controller)
        .session_management
        .inspection
        .expect("inspection for the second session");
    assert_eq!(
        inspection
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-provider")
    );
    assert_eq!(inspection.catalog_status, LoadStatus::Ready);
}

#[tokio::test]
async fn active_load_model_catalog_resolves_agent_for_persistence_without_hydrating() {
    let backend = BarrierBackend::new();
    seed_backend_agent_mapping(&backend, "host-1", "session-active", "agent-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-only-provider");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-active");
    open_active_session(&controller, &session);

    controller
        .dispatch(AppAction::LoadModelCatalog)
        .await
        .expect("active catalog load");
    let management = all(&controller).session_management;
    assert_eq!(
        management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("openai"),
        "load_model_catalog keeps its live-only hydration semantics"
    );
    let saved = backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].0, "host-1");
    assert_eq!(
        saved[0].1, "agent-a",
        "the persisted catalog must use the resolved authoritative Agent"
    );
    assert_eq!(saved[0].2.groups[0].id, "openai");
}

#[tokio::test]
async fn in_flight_agent_reassignment_does_not_poison_the_old_agent_cache() {
    let mut backend = BarrierBackend::new();
    seed_backend_agent_mapping(&backend, "host-1", "session-in-flight", "agent-a");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.catalog_entered = Some(Arc::clone(&entered));
    backend.catalog_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-in-flight");
    open_active_session(&controller, &session);

    let load = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::LoadModelCatalog).await })
    };
    entered.notified().await;
    // The session is reassigned while the live catalog read is in flight.
    seed_backend_agent_mapping(&backend, "host-1", "session-in-flight", "agent-b");
    release.notify_one();
    load.await
        .expect("load task")
        .expect("the live catalog read still completes");

    let saved = backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs");
    assert!(
        saved.is_empty(),
        "a reassignment during the live read must skip persistence under old Agent A"
    );
    assert!(backend
        .cached_model_catalogs
        .lock()
        .expect("cached model catalogs")
        .get(&("host-1".to_owned(), "agent-a".to_owned()))
        .is_none());
    let management = all(&controller).session_management;
    assert!(
        management.catalog.is_none(),
        "the invalidated catalog fence must reject the late A result"
    );
    assert_eq!(management.catalog_status, LoadStatus::Idle);
}

#[tokio::test]
async fn conditional_write_rejection_reresolves_agent_and_invalidates_fence() {
    let mut backend = BarrierBackend::new();
    seed_backend_agent_mapping(&backend, "host-1", "session-post-recheck", "agent-a");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.save_catalog_entered = Some(Arc::clone(&entered));
    backend.save_catalog_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-post-recheck");
    open_active_session(&controller, &session);

    let load = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::LoadModelCatalog).await })
    };
    // The pre-write re-check passed under Agent A; now the atomic save pauses
    // before checking the mapping itself.
    entered.notified().await;
    seed_backend_agent_mapping(&backend, "host-1", "session-post-recheck", "agent-b");
    release.notify_one();
    load.await
        .expect("load task")
        .expect("the live catalog read still completes");

    assert!(backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs")
        .is_empty());
    let management = all(&controller).session_management;
    assert!(
        management.catalog.is_none(),
        "the post-rejection re-resolve must invalidate the old catalog fence"
    );
    assert_eq!(management.catalog_status, LoadStatus::Idle);
    let memo = controller.shared.update(|state| {
        state
            .session_management
            .agent_id_for("host-1", "session-post-recheck")
    });
    assert_eq!(
        memo.as_deref(),
        Some("agent-b"),
        "the controller must re-resolve the persisted mapping after the write rejects"
    );
}

#[tokio::test]
async fn authoritative_cache_deletion_prunes_memo_catalog_and_fence() {
    let mut backend = BarrierBackend::new();
    backend.cached_agent_lookup_authoritative = true;
    backend.catalog_offline = true;
    seed_backend_agent_mapping(&backend, "host-1", "session-pruned", "agent-a");
    seed_backend_model_catalog(&backend, "host-1", "agent-a", "cached-provider");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-pruned");
    open_active_session(&controller, &session);

    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await;
    assert_eq!(
        all(&controller)
            .session_management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("cached-provider")
    );
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-1", "session-pruned")
        }),
        Some("agent-a".to_owned())
    );

    // The authoritative cache row/mapping is deleted; details are unavailable
    // (BarrierBackend's default Unsupported path), so the stale memo must be
    // pruned instead of keeping the old Agent's mapping and catalog.
    backend
        .cached_session_agents
        .lock()
        .expect("cached session agents")
        .remove(&("host-1".to_owned(), "session-pruned".to_owned()));
    let _ = controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await;
    let management = all(&controller).session_management;
    assert!(management.catalog.is_none());
    assert_eq!(management.catalog_status, LoadStatus::Idle);
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-1", "session-pruned")
        }),
        None
    );
    assert_eq!(
        backend
            .details_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "an authoritative miss must try GetSession before pruning"
    );
    assert!(backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs")
        .is_empty());
}

#[tokio::test]
async fn scenario_backend_keeps_memo_fallback_when_cache_is_not_authoritative() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await
        .expect("scenario session model");
    // Scenario has no authoritative cache; the details fallback materialized
    // the memo, and a second resolution must keep memo/catalog rather than prune.
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-local", "session-idle")
        }),
        Some("agent-1".to_owned())
    );
    controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await
        .expect("scenario session model again");
    let management = all(&controller).session_management;
    assert!(management.catalog.is_some());
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-local", "session-idle")
        }),
        Some("agent-1".to_owned())
    );
    assert!(matches!(
        backend
            .cached_session_agent("host-local", "session-idle")
            .await,
        Ok(crate::app_state::backend::CachedAgentLookup::Unsupported)
    ));
}

#[tokio::test]
async fn deep_link_without_cached_mapping_uses_details_to_hydrate_and_persist() {
    let mut backend = BarrierBackend::new();
    backend.cached_agent_lookup_authoritative = true;
    backend.session_details = Some(cached_session_summary("session-no-cache", "agent-b"));
    seed_backend_model_catalog(&backend, "host-1", "agent-b", "cached-provider");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-no-cache");
    open_active_session(&controller, &session);
    assert!(all(&controller).session_management.catalog.is_none());

    controller
        .dispatch(AppAction::LoadSessionModelCatalog {
            session: session.clone(),
        })
        .await
        .expect("catalog from details fallback");

    let management = all(&controller).session_management;
    assert_eq!(
        management
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("openai")
    );
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-1", "session-no-cache")
        }),
        Some("agent-b".to_owned())
    );
    assert_eq!(
        backend
            .details_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(
        backend
            .cached_catalog_reads
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1,
        "the per-Agent cached catalog must be hydrated before the live read"
    );
    let saved = backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs");
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].0, "host-1");
    assert_eq!(
        saved[0].1, "agent-b",
        "details fallback must persist the catalog under the discovered Agent"
    );
    assert_eq!(
        backend
            .cached_session_agents
            .lock()
            .expect("cached session agents")
            .get(&("host-1".to_owned(), "session-no-cache".to_owned()))
            .map(String::as_str),
        Some("agent-b"),
        "a details read writes the session→Agent mapping through"
    );
}

#[tokio::test]
async fn successful_write_followed_by_reassignment_invalidates_late_apply() {
    let mut backend = BarrierBackend::new();
    seed_backend_agent_mapping(&backend, "host-1", "session-post-write", "agent-a");
    let after_entered = Arc::new(tokio::sync::Notify::new());
    let after_release = Arc::new(tokio::sync::Notify::new());
    backend.save_catalog_after_entered = Some(Arc::clone(&after_entered));
    backend.save_catalog_after_release = Some(Arc::clone(&after_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host-1", "session-post-write");
    open_active_session(&controller, &session);

    let load = {
        let controller = controller.clone();
        tokio::spawn(async move { controller.dispatch(AppAction::LoadModelCatalog).await })
    };
    // The conditional write completed under Agent A and is now paused before
    // returning to the controller.
    after_entered.notified().await;
    seed_backend_agent_mapping(&backend, "host-1", "session-post-write", "agent-b");
    after_release.notify_one();
    load.await
        .expect("load task")
        .expect("the live catalog read still completes");

    let saved = backend
        .saved_model_catalogs
        .lock()
        .expect("saved model catalogs");
    assert_eq!(saved.len(), 1);
    assert_eq!(
        saved[0].1, "agent-a",
        "the atomic write succeeded while Agent A was still mapped"
    );
    drop(saved);
    let management = all(&controller).session_management;
    assert!(
        management.catalog.is_none(),
        "the post-save re-resolve must invalidate the fence after a reassignment"
    );
    assert_eq!(management.catalog_status, LoadStatus::Idle);
    assert_eq!(
        controller.shared.update(|state| {
            state
                .session_management
                .agent_id_for("host-1", "session-post-write")
        }),
        Some("agent-b".to_owned())
    );
}

#[tokio::test]
async fn slow_agent_resolve_does_not_steal_inspection_from_another_session() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cached_agent_lookup_authoritative = true;
    backend
        .session_details_by_key
        .lock()
        .expect("session details")
        .insert(
            ("host-1".to_owned(), "session-x".to_owned()),
            cached_session_summary("session-x", "agent-x"),
        );
    backend
        .session_details_by_key
        .lock()
        .expect("session details")
        .insert(
            ("host-1".to_owned(), "session-z".to_owned()),
            cached_session_summary("session-z", "agent-z"),
        );
    backend.details_entered = Some(Arc::clone(&entered));
    backend.details_release = Some(Arc::clone(&release));
    backend.details_block_session = Some("session-x".to_owned());
    backend
        .details_block_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    // X needs the slow details fallback; Z resolves from its cached mapping.
    seed_backend_agent_mapping(&backend, "host-1", "session-z", "agent-z");
    seed_backend_model_catalog(&backend, "host-1", "agent-z", "cached-z");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let x = SessionRef::new("host-1", "session-x");
    let z = SessionRef::new("host-1", "session-z");

    let load_x = {
        let controller = controller.clone();
        let x = x.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessionModelCatalog { session: x })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("X must reach its slow GetSession resolver");

    // While X is stuck resolving, Z takes over inspection with its details and
    // catalog. The old pre-fix code bound X's target only after the resolver, so
    // X's late continuation would overwrite Z's inspection state.
    controller
        .dispatch(AppAction::LoadSessionDetails { session: z.clone() })
        .await
        .expect("Z details");
    controller
        .dispatch(AppAction::LoadSessionModelCatalog { session: z.clone() })
        .await
        .expect("Z catalog");
    let before = all(&controller).session_management;
    let inspection = before.inspection.clone().expect("Z inspection");
    assert_eq!(inspection.session, z);
    assert_eq!(
        inspection
            .details
            .as_ref()
            .map(|details| details.session_id.as_str()),
        Some("session-z")
    );
    assert_eq!(
        inspection
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("openai")
    );

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), load_x)
        .await
        .expect("X load must finish after release")
        .expect("X load task")
        .expect("X catalog load still completes");

    let after = all(&controller).session_management;
    let inspection = after.inspection.expect("inspection remains bound to Z");
    assert_eq!(
        inspection.session, z,
        "a late X resolve must not move inspection away from Z"
    );
    assert_eq!(
        inspection
            .details
            .as_ref()
            .map(|details| details.session_id.as_str()),
        Some("session-z"),
        "Z details must survive X's resolver continuation"
    );
    assert_eq!(
        inspection
            .catalog
            .as_ref()
            .map(|catalog| catalog.providers[0].id.as_str()),
        Some("openai"),
        "Z catalog must survive X's resolver continuation"
    );
}

#[tokio::test]
async fn slow_agent_resolve_does_not_steal_inspection_session_model_from_another_session() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cached_agent_lookup_authoritative = true;
    backend
        .session_details_by_key
        .lock()
        .expect("session details")
        .insert(
            ("host-1".to_owned(), "session-x".to_owned()),
            cached_session_summary("session-x", "agent-x"),
        );
    backend
        .session_details_by_key
        .lock()
        .expect("session details")
        .insert(
            ("host-1".to_owned(), "session-z".to_owned()),
            cached_session_summary("session-z", "agent-z"),
        );
    backend.details_entered = Some(Arc::clone(&entered));
    backend.details_release = Some(Arc::clone(&release));
    backend.details_block_session = Some("session-x".to_owned());
    backend
        .details_block_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    backend
        .session_models
        .lock()
        .expect("session models")
        .push_back(Ok(crate::api::SessionModel {
            pending: None,
            last_used: None,
            default_selection: None,
            default_is_fallback: false,
            next: None,
            pending_known: true,
        }));
    seed_backend_agent_mapping(&backend, "host-1", "session-z", "agent-z");
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);
    let x = SessionRef::new("host-1", "session-x");
    let z = SessionRef::new("host-1", "session-z");

    let load_x = {
        let controller = controller.clone();
        let x = x.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessionModel { session: x })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("X must reach its slow GetSession resolver");

    controller
        .dispatch(AppAction::LoadSessionDetails { session: z.clone() })
        .await
        .expect("Z details");
    controller
        .dispatch(AppAction::LoadSessionModel { session: z.clone() })
        .await
        .expect("Z session model");
    let before = all(&controller)
        .session_management
        .inspection
        .clone()
        .expect("Z inspection");
    assert_eq!(before.session, z);
    assert!(before.session_model.is_some());

    release.notify_one();
    let _ = tokio::time::timeout(Duration::from_secs(5), load_x)
        .await
        .expect("X load must finish after release")
        .expect("X load task");

    let inspection = all(&controller)
        .session_management
        .inspection
        .expect("inspection remains bound to Z");
    assert_eq!(
        inspection.session, z,
        "a late X model resolve must not move inspection away from Z"
    );
    assert_eq!(
        inspection
            .details
            .as_ref()
            .map(|details| details.session_id.as_str()),
        Some("session-z")
    );
    assert!(
        inspection.session_model.is_some(),
        "Z's session model must survive X's resolver continuation"
    );
}

#[tokio::test]
async fn slow_agent_resolve_cannot_recreate_inspection_for_removed_host() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.cached_agent_lookup_authoritative = true;
    backend
        .session_details_by_key
        .lock()
        .expect("session details")
        .insert(
            ("host-1".to_owned(), "session-x".to_owned()),
            cached_session_summary("session-x", "agent-x"),
        );
    backend.details_entered = Some(Arc::clone(&entered));
    backend.details_release = Some(Arc::clone(&release));
    backend.details_block_session = Some("session-x".to_owned());
    backend
        .details_block_once
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let x = SessionRef::new("host-1", "session-x");

    let load_x = {
        let controller = controller.clone();
        let x = x.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessionModelCatalog { session: x })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("X must reach its slow GetSession resolver");

    // An account refresh removed this Cloud-only Host while X was resolving;
    // the identity token is unchanged, so only the bound fence/target protects
    // the cleared inspection from being recreated after the await.
    controller
        .shared
        .update(|state| state.clear_hosts_from_stores(&["host-1".to_owned()]));
    assert!(all(&controller).session_management.inspection.is_none());

    release.notify_one();
    tokio::time::timeout(Duration::from_secs(5), load_x)
        .await
        .expect("X load must finish after release")
        .expect("X load task")
        .expect("X catalog load still completes");

    let management = all(&controller).session_management;
    assert!(
        management.inspection.is_none(),
        "a late X resolver continuation must not recreate inspection for a removed Host"
    );
    assert!(management.details.is_none());
}

fn cloud_shell_status(
    account: crate::app_state::snapshot::CloudAccountProfile,
) -> crate::app_state::backend::ShellStatus {
    crate::app_state::backend::ShellStatus {
        signed_in: true,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account),
            ..Default::default()
        },
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".into(),
            display_name: "Cloud Host".into(),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    }
}

fn cloud_account_session(
    session_id: &str,
    state: &str,
) -> crate::app_state::snapshot::CloudAccountSessionInfo {
    crate::app_state::snapshot::CloudAccountSessionInfo {
        session_id: session_id.into(),
        instance_id: "ios".into(),
        expires_at: 1_800_000_000,
        state: state.into(),
    }
}

fn cloud_client_device(
    client_id: &str,
    is_current: bool,
) -> crate::app_state::snapshot::CloudClientDeviceInfo {
    crate::app_state::snapshot::CloudClientDeviceInfo {
        client_id: client_id.into(),
        device_name: client_id.into(),
        platform: "ios".into(),
        state: "active".into(),
        is_current,
        ..Default::default()
    }
}

#[tokio::test]
async fn revoking_the_current_cloud_device_signs_out_and_clears_host_projections() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    *backend.cloud_device_rows.lock().expect("cloud device rows") = vec![
        cloud_client_device("device-current", true),
        cloud_client_device("device-other", false),
    ];
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDevices)
        .await
        .expect("devices");
    assert_eq!(shell(&controller).cloud.devices.len(), 2);

    controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-current".into(),
        })
        .await
        .expect("revoke current device");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_none(),
        "removing the current installation must sign the shell out"
    );
    assert!(
        cloud.devices.is_empty(),
        "a signed-out shell must not retain the removed device list"
    );
    assert!(!cloud.logout_pending);
    assert!(
        shell(&controller).hosts.is_empty(),
        "the removed installation's Host projections must be cleared"
    );
    assert_eq!(
        shell(&controller).auth,
        crate::app_state::snapshot::AuthState::SignedOut
    );
    assert_eq!(
        backend
            .cloud_revoke_device_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert!(
        backend
            .stop_host_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1,
        "the Host monitor for the removed installation must stop"
    );
}

#[tokio::test]
async fn revoking_another_cloud_device_keeps_the_signed_in_shell_and_refreshes_devices() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    *backend.cloud_device_rows.lock().expect("cloud device rows") = vec![
        cloud_client_device("device-current", true),
        cloud_client_device("device-other", false),
    ];
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDevices)
        .await
        .expect("devices");

    controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-other".into(),
        })
        .await
        .expect("revoke other device");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_some(),
        "another device's removal keeps us signed in"
    );
    assert_eq!(
        cloud
            .devices
            .iter()
            .map(|device| device.client_id.as_str())
            .collect::<Vec<_>>(),
        vec!["device-current"]
    );
    assert!(cloud.devices[0].is_current);
    assert_eq!(shell(&controller).hosts.len(), 1);
    assert_eq!(
        backend
            .cloud_devices_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the successful revocation refreshes the device list once"
    );
}

#[tokio::test]
async fn an_older_cloud_sessions_read_cannot_revive_a_revoked_session() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    *backend
        .cloud_sessions_rows
        .lock()
        .expect("cloud session rows") = vec![
        cloud_account_session("session-1", "active"),
        cloud_account_session("session-2", "active"),
    ];
    backend.cloud_sessions_entered = Some(Arc::clone(&entered));
    backend.cloud_sessions_release = Some(Arc::clone(&release));
    backend.cloud_sessions_hold_call = Some(1);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudAccountSessions)
        .await
        .expect("initial sessions");
    assert_eq!(
        shell(&controller)
            .cloud
            .sessions
            .iter()
            .map(|session| session.state.as_str())
            .collect::<Vec<_>>(),
        vec!["active", "active"]
    );

    // An in-flight pre-revoke sessions read starts before the revocation.
    let older = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move { controller.dispatch(AppAction::CloudAccountSessions).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::CloudRevokeSession {
            session_id: "session-2".into(),
        })
        .await
        .expect("revoke session");
    let revoked = shell(&controller).cloud.sessions;
    assert_eq!(
        revoked
            .iter()
            .find(|session| session.session_id == "session-2")
            .map(|session| session.state.as_str()),
        Some("revoked"),
        "the revocation must mark the session revoked"
    );

    release.notify_one();
    older.await.expect("join older read").expect("older read");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud
            .sessions
            .iter()
            .find(|session| session.session_id == "session-2")
            .map(|session| session.state.as_str()),
        Some("revoked"),
        "a slower pre-revoke read must not revive the revoked session"
    );
}

#[tokio::test]
async fn an_older_cloud_devices_read_cannot_restore_a_revoked_device() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(vec![cloud_directory_host("host-1", "absent", true)]);
    *backend.cloud_device_rows.lock().expect("cloud device rows") = vec![
        cloud_client_device("device-current", true),
        cloud_client_device("device-other", false),
    ];
    backend.cloud_devices_entered = Some(Arc::clone(&entered));
    backend.cloud_devices_release = Some(Arc::clone(&release));
    backend.cloud_devices_hold_call = Some(1);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("cloud directory");
    controller
        .dispatch(AppAction::CloudDevices)
        .await
        .expect("initial devices");

    // An in-flight pre-revoke device read starts before the revocation.
    let older = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDevices).await })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-other".into(),
        })
        .await
        .expect("revoke device");
    let refreshed = shell(&controller).cloud.devices;
    assert_eq!(
        refreshed
            .iter()
            .map(|device| device.client_id.as_str())
            .collect::<Vec<_>>(),
        vec!["device-current"],
        "the post-revoke read must remove the revoked device"
    );

    release.notify_one();
    older.await.expect("join older read").expect("older read");

    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud
            .devices
            .iter()
            .map(|device| device.client_id.as_str())
            .collect::<Vec<_>>(),
        vec!["device-current"],
        "a slower pre-revoke read must not restore the revoked device"
    );
}

#[tokio::test]
async fn a_revoke_whose_quota_retry_connect_fails_still_fences_older_devices_reads() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(vec![cloud_directory_host("host-1", "absent", true)]);
    *backend.cloud_device_rows.lock().expect("cloud device rows") = vec![
        cloud_client_device("device-current", true),
        cloud_client_device("device-other", false),
    ];
    backend.cloud_devices_entered = Some(Arc::clone(&entered));
    backend.cloud_devices_release = Some(Arc::clone(&release));
    backend.cloud_devices_hold_call = Some(0);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("cloud directory");
    // Prime a quota-blocked connect so revocation triggers a connect retry.
    *backend.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::DeviceQuotaExceeded);
    let err = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-1".into(),
        })
        .await
        .expect_err("quota exceeded");
    assert_eq!(err.code, ErrorCode::DeviceQuotaExceeded);
    assert!(shell(&controller).cloud.removal_retry.is_some());

    // Start a pre-revoke device listing that holds the old two-device snapshot.
    let older = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move { controller.dispatch(AppAction::CloudDevices).await })
    };
    entered.notified().await;

    // Revocation succeeds, then the quota-retry connect fails (`cloud_connect`
    // is unset -> `Unsupported`) before the post-revoke devices refresh runs.
    // The fence must already be advanced.
    let retry_err = controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-other".into(),
        })
        .await
        .expect_err("retry connect failure");
    assert_eq!(retry_err.code, ErrorCode::Unsupported);
    assert_eq!(
        backend
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "revocation must have succeeded and retried the quota-blocked connect"
    );

    release.notify_one();
    older.await.expect("join older read").expect("older read");

    let cloud = shell(&controller).cloud;
    let ids: Vec<&str> = cloud
        .devices
        .iter()
        .map(|device| device.client_id.as_str())
        .collect();
    assert_eq!(
        ids,
        vec!["device-current"],
        "the post-revoke refresh reflects the removed device and a slower pre-revoke listing cannot restore it even if the quota retry connect fails"
    );
    assert!(
        cloud
            .devices
            .iter()
            .all(|device| device.client_id != "device-other"),
        "the revoked device must not remain cached after retry failure"
    );
}

#[tokio::test]
async fn a_revoke_that_ends_the_current_session_signs_out_without_a_current_marker() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend
        .cloud_revoke_device_ends_session
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDevices)
        .await
        .expect("devices");

    // The cached list did not mark this client current, but revoking it ended
    // the App session; the post-revoke refresh reports authentication loss.
    controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-unlisted".into(),
        })
        .await
        .expect("revoke device");

    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_none(),
        "a revocation that ends the current session must sign the shell out"
    );
    assert!(
        shell(&controller).hosts.is_empty(),
        "the ended installation keeps no Host projections"
    );
}

/// Disabling an account revokes every Cloud App session. Any signed-in Cloud
/// operation can then observe the 401, not just the account refresh. Each one
/// must return the shell to the signed-out state instead of keeping a dead
/// account visible and inviting retries against an account that cannot sign
/// in.
#[tokio::test]
async fn cloud_authentication_loss_on_operations_returns_the_shell_to_signed_out() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let actions = [
        AppAction::CloudDirectory,
        AppAction::CloudDevices,
        AppAction::CloudAccountSessions,
        AppAction::CloudRevokeSession {
            session_id: "session-1".into(),
        },
        AppAction::CloudRevokeAllSessions,
        AppAction::CloudRevokeDevice {
            client_id: "device-other".into(),
        },
        AppAction::CloudRemoveHost {
            host_id: "host-cloud".into(),
        },
        AppAction::RevokeCloudHost {
            host_id: "host-cloud".into(),
        },
        AppAction::ConnectCloud {
            host_id: "host-cloud".into(),
        },
    ];
    for action in actions {
        let mut backend = BarrierBackend::new();
        backend.shell_first = Some(cloud_shell_status(account.clone()));
        *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
        *backend.cloud_device_rows.lock().expect("cloud device rows") =
            vec![cloud_client_device("device-other", false)];
        backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
            host_id: "host-cloud".into(),
            display_name: "Cloud Host".into(),
            device_access: "ready".into(),
            displayed_online: false,
            can_remove: false,
            ..Default::default()
        }]);
        let backend = Arc::new(backend);
        let controller = AppController::new(backend.clone());
        controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect("cloud shell");
        controller
            .dispatch(AppAction::CloudDirectory)
            .await
            .expect("initial directory");
        *backend.cloud_failure.lock().expect("cloud failure") =
            Some(crate::api::CoreError::AuthenticationRequired);

        let error = controller
            .dispatch(action.clone())
            .await
            .expect_err("authentication loss fails the operation");
        assert!(
            matches!(
                error.code,
                ErrorCode::Unauthorized
                    | ErrorCode::AuthenticationRequired
                    | ErrorCode::AuthorizationExpired
            ),
            "{action:?}: {error:?}"
        );
        let cloud = shell(&controller).cloud;
        assert!(
            cloud.account.is_none(),
            "{action:?} must sign out a revoked account session"
        );
        assert!(
            cloud.error.is_some(),
            "{action:?} must keep the authentication failure visible"
        );
    }
}

/// Revoking this device's grant for one Cloud Host is a signed-in operation
/// too. A revoked account session or disabled account (401) must end the
/// signed-in shell, not leave stale Host rows and a stale account visible.
#[tokio::test]
async fn revoke_cloud_host_authentication_loss_signs_out_the_shell() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    for failure in [
        crate::api::CoreError::Unauthorized,
        crate::api::CoreError::AuthenticationRequired,
    ] {
        let mut backend = BarrierBackend::new();
        backend.shell_first = Some(cloud_shell_status(account.clone()));
        *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
        backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
            host_id: "host-cloud".into(),
            display_name: "Cloud Host".into(),
            device_access: "ready".into(),
            displayed_online: false,
            can_remove: false,
            ..Default::default()
        }]);
        let backend = Arc::new(backend);
        let controller = AppController::new(backend.clone());
        controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect("cloud shell");
        controller
            .dispatch(AppAction::CloudDirectory)
            .await
            .expect("initial directory");
        *backend.cloud_failure.lock().expect("cloud failure") = Some(failure);

        let error = controller
            .dispatch(AppAction::RevokeCloudHost {
                host_id: "host-cloud".into(),
            })
            .await
            .expect_err("authentication loss fails the revocation");
        assert!(
            matches!(
                error.code,
                ErrorCode::Unauthorized | ErrorCode::AuthenticationRequired
            ),
            "{error:?}"
        );
        let cloud = shell(&controller).cloud;
        assert!(
            cloud.account.is_none(),
            "a revoked account session must sign out the shell"
        );
        assert!(cloud.error.is_some());
        assert_eq!(
            cloud.error_scope,
            Some(crate::app_state::stores::cloud::SCOPE_REVOKE)
        );
        assert!(
            shell(&controller).hosts.is_empty(),
            "the signed-out shell keeps no stale Host projections"
        );
    }
}

/// A non-authentication failure (for example a transient Host/Access outage)
/// keeps the signed-in account, directory and Host projections intact so the
/// user can retry the revocation.
#[tokio::test]
async fn revoke_cloud_host_non_auth_failure_keeps_the_signed_in_shell() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-cloud".into(),
        display_name: "Cloud Host".into(),
        device_access: "ready".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("initial directory");
    *backend.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::HostOffline);

    let error = controller
        .dispatch(AppAction::RevokeCloudHost {
            host_id: "host-cloud".into(),
        })
        .await
        .expect_err("transient failure");
    assert_eq!(error.code, ErrorCode::HostOffline);
    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_some(),
        "a transient failure must keep the signed-in account"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_REVOKE)
    );
    assert_eq!(
        shell(&controller)
            .hosts
            .iter()
            .map(|host| host.host_id.as_str())
            .collect::<Vec<_>>(),
        vec!["host-cloud"]
    );
    assert_eq!(cloud.directory.len(), 1);
}

/// `authorization_expired` is a pairing authorization refusal, not loss of the
/// signed-in account session. Keep the shell signed in so the user can recover
/// the Host pairing without being sent through sign-in again.
#[tokio::test]
async fn a_pairing_authorization_expiry_keeps_the_signed_in_shell() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-cloud".into(),
        display_name: "Cloud Host".into(),
        device_access: "eligible".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("initial directory");
    *backend.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::AuthorizationExpired);

    let error = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-cloud".into(),
        })
        .await
        .expect_err("pairing authorization expired");
    assert_eq!(error.code, ErrorCode::AuthorizationExpired);
    let cloud = shell(&controller).cloud;
    assert!(
        cloud.account.is_some(),
        "a pairing authorization expiry must not sign out the account"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::stores::cloud::SCOPE_CONNECT)
    );
}

/// A removed Cloud Host is gone from the directory and from the local pairing.
/// The shell's paired-Host projection must follow without waiting for an
/// unrelated refresh, or the user keeps seeing a computer that can no longer
/// be connected.
#[tokio::test]
async fn removing_a_cloud_host_refreshes_the_paired_shell_projection() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    let mut after = cloud_shell_status(account.clone());
    after.hosts.clear();
    backend.shell_after = Some(after);
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(Vec::new());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend);
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");
    assert_eq!(shell(&controller).hosts.len(), 1);

    controller
        .dispatch(AppAction::CloudRemoveHost {
            host_id: "host-cloud".into(),
        })
        .await
        .expect("remove host");
    assert!(
        shell(&controller).hosts.is_empty(),
        "the removed Host must leave the paired shell projection"
    );
}

/// A Cloud installation removed from another device receives global
/// `device_revoked` on its next pairing attempt. The shell enters its blocking
/// revoked state, whose only Cloud action is Forget. Device-mode forget is
/// still guarded by the retained local pairing (Conflict), so the blocking
/// state survives; local-only forget is the reset that clears it and starts a
/// fresh identity. This records the exact Core/app-state contract the shell
/// must implement (iOS RevokedDeviceView should use local forget for Cloud).
#[tokio::test]
async fn a_revoked_cloud_installation_requires_local_forget_from_the_revoked_state() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let paired_shell = crate::app_state::backend::ShellStatus {
        signed_in: true,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account.clone()),
            directory: vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
                host_id: "host-cloud".into(),
                display_name: "Cloud Host".into(),
                enrolled: true,
                online: true,
                pairing_eligible: true,
                device_access: "absent".into(),
                displayed_online: false,
                can_remove: false,
                ..Default::default()
            }],
            ..Default::default()
        },
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".into(),
            display_name: "Cloud Host".into(),
            online: true,
            ..crate::api::HostInfo::default()
        }],
        ..crate::app_state::backend::ShellStatus::default()
    };
    let local_forget_shell = crate::app_state::backend::ShellStatus {
        signed_in: true,
        service: "whalerein_cloud".into(),
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account.clone()),
            ..Default::default()
        },
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_shell);
    backend.shell_after = Some(local_forget_shell);
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    backend.cloud_directory = Some(vec![crate::app_state::snapshot::CloudDirectoryHostEntry {
        host_id: "host-cloud".into(),
        display_name: "Cloud Host".into(),
        enrolled: true,
        online: true,
        pairing_eligible: true,
        device_access: "absent".into(),
        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
        ..Default::default()
    }]);
    backend.cloud_connect_revoked = true;
    backend.forget_device_conflict = true;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("paired cloud shell");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("cloud directory");
    assert_eq!(shell(&controller).hosts.len(), 1);
    assert_eq!(shell(&controller).access, AccessState::None);

    let revoked = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-cloud".into(),
        })
        .await
        .expect_err("global device_revoked refuses pairing");
    assert_eq!(revoked.code, ErrorCode::Revoked);
    assert_eq!(
        shell(&controller).access,
        AccessState::Revoked,
        "a global revocation enters the blocking revoked state"
    );

    let guarded = controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect_err("device-mode forget is guarded by the retained local pairing");
    assert_eq!(guarded.code, ErrorCode::Conflict);
    assert_eq!(
        shell(&controller).access,
        AccessState::Revoked,
        "a failed device-mode forget leaves the revoked block in place"
    );
    assert_eq!(
        shell(&controller).hosts.len(),
        1,
        "a failed forget keeps the local Host projection"
    );

    controller
        .dispatch(AppAction::ForgetLocalDevice)
        .await
        .expect("local-only forget is the reset for a revoked installation");
    let reset = shell(&controller);
    assert_eq!(
        reset.access,
        AccessState::None,
        "local forget clears the revoked block"
    );
    assert!(reset.hosts.is_empty());
    assert_eq!(
        reset.auth,
        crate::app_state::snapshot::AuthState::SignedIn,
        "the Cloud account itself stays signed in after a local identity reset"
    );
    assert!(reset.cloud.account.is_some());
}

/// Minimal `SessionSummary` for the cold-start tests below.
fn cached_summary(id: &str, cwd: &str) -> crate::api::SessionSummary {
    crate::api::SessionSummary {
        session_id: id.into(),
        title: format!("Session {id}"),
        cwd: cwd.into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms: 2,
        running: false,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: String::new(),
        history_cursor: String::new(),
        source_capabilities: None,
        queued_prompts: 0,
        archived: false,
        instance_id: "agent".into(),
        needs_confirmation: false,
    }
}

/// One Host-scoped page returned by the fake backend.
fn cached_page(id: &str, cwd: &str) -> crate::api::SessionList {
    crate::api::SessionList {
        sessions: vec![cached_summary(id, cwd)],
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    }
}

fn cached_host(name: &str) -> crate::api::HostInfo {
    crate::api::HostInfo {
        host_id: name.to_owned(),
        display_name: format!("Host {name}"),
        online: true,
        ..crate::api::HostInfo::default()
    }
}

fn cloud_local_shell(account_id: &str) -> crate::app_state::backend::ShellStatus {
    let mut account = crate::app_state::scenario::scenario_cloud_account();
    account.account_id = account_id.to_owned();
    crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        service: "whalerein_cloud".into(),
        device_access: "ready".into(),
        default_host: Some("host-cloud".into()),
        hosts: vec![cached_host("host-cloud")],
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account),
            current_session_id: Some("app-session".into()),
            ..crate::app_state::snapshot::CloudSnapshot::default()
        },
        ..crate::app_state::backend::ShellStatus::default()
    }
}

#[tokio::test]
async fn bootstrap_publishes_the_cache_projection_before_any_network_await() {
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-local".into()),
        hosts: vec![cached_host("host-local")],
        last_session: Some(crate::app_state::snapshot::LastSessionRef {
            host_id: "host-local".into(),
            session_id: "session-cached".into(),
            title: "Cached".into(),
        }),
        ..crate::app_state::backend::ShellStatus::default()
    });
    backend.cached_session_rows = Some(vec![cached_summary("session-cached", "/work/cached")]);
    // Authoritative results that must replace the cache projection afterwards.
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-local".into()),
        hosts: vec![cached_host("host-local"), cached_host("host-network")],
        ..crate::app_state::backend::ShellStatus::default()
    });
    backend.sessions = Some(cached_page("session-remote", "/work/remote"));
    let shell_entered = Arc::new(tokio::sync::Notify::new());
    let shell_release = Arc::new(tokio::sync::Notify::new());
    backend.shell_entered = Some(Arc::clone(&shell_entered));
    backend.shell_release = Some(Arc::clone(&shell_release));
    let sessions_entered = Arc::new(tokio::sync::Notify::new());
    let sessions_release = Arc::new(tokio::sync::Notify::new());
    backend.sessions_entered = Some(Arc::clone(&sessions_entered));
    backend.sessions_release = Some(Arc::clone(&sessions_release));
    // The observation must settle Live after the reattach, like a real watch.
    backend.observe_live = true;
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");

    // Both background branches are parked on their network barriers, so the
    // state visible now can only have come from the local cache read.
    tokio::time::timeout(Duration::from_secs(5), shell_entered.notified())
        .await
        .expect("the control branch reaches the network shell read");
    tokio::time::timeout(Duration::from_secs(5), sessions_entered.notified())
        .await
        .expect("the data branch reaches the network page read");

    let snapshot = all(&controller);
    assert_eq!(
        snapshot.shell.hosts.len(),
        1,
        "the cache Host list was published before any network result"
    );
    assert_eq!(snapshot.shell.hosts[0].host_id, "host-local");
    assert!(snapshot.session_list.showing_cached);
    assert_eq!(snapshot.session_list.rows.len(), 1);
    assert_eq!(snapshot.session_list.rows[0].session_id, "session-cached");

    // Phase 1 is the purely local read; the control plane asks for exactly one
    // directory probe and never verifies `/api/v1/client/me`.
    let options = backend
        .shell_load_options
        .lock()
        .expect("shell load options")
        .clone();
    assert_eq!(options.first().copied(), Some((false, false)));
    assert!(
        options.contains(&(false, true)),
        "the control plane probes `/v1/hosts` once: {options:?}"
    );
    assert!(
        !options.iter().any(|(verify, _)| *verify),
        "Bootstrap never checks `/client/me`: {options:?}"
    );

    shell_release.notify_one();
    sessions_release.notify_one();
    wait_until(&controller, |controller| {
        let snapshot = all(controller);
        !snapshot.shell.loading
            && snapshot.shell.hosts.len() == 2
            && snapshot
                .session_list
                .rows
                .iter()
                .any(|row| row.session_id == "session-remote")
    })
    .await;
    let snapshot = all(&controller);
    assert!(snapshot.shell.error.is_none());
    assert!(
        !snapshot.session_list.showing_cached,
        "the fresh page replaces the cached projection"
    );
}

#[tokio::test]
async fn bootstrap_paints_and_monitors_the_last_session_host_over_default_host() {
    let shell = crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-a".into()),
        hosts: vec![cached_host("host-a"), cached_host("host-b")],
        last_session: Some(crate::app_state::snapshot::LastSessionRef {
            host_id: "host-b".into(),
            session_id: "session-b".into(),
            title: "Last on B".into(),
        }),
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(shell.clone());
    backend.shell_first = Some(shell);
    backend.cached_session_rows = Some(vec![cached_summary("session-b", "/work/b")]);
    backend.sessions = Some(cached_page("session-b", "/work/b"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    let snapshot = all(&controller);
    assert_eq!(
        snapshot.session_list.host_id, "host-b",
        "Bootstrap's first page must belong to the last-session Host, not the configured default"
    );

    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .as_slice(),
        &["host-b".to_owned()],
        "cold start must wake the last-session Host's connection"
    );
    assert_eq!(
        backend
            .monitored_host_ids
            .lock()
            .expect("monitored host ids")
            .as_slice(),
        &[vec!["host-b".to_owned()]],
        "cold start must monitor the same Host whose page it painted"
    );
}

#[tokio::test]
async fn a_second_bootstrap_keeps_the_current_active_host_target() {
    let shell = crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-a".into()),
        hosts: vec![cached_host("host-a"), cached_host("host-b")],
        last_session: Some(crate::app_state::snapshot::LastSessionRef {
            host_id: "host-a".into(),
            session_id: "session-a".into(),
            title: "Last on A".into(),
        }),
        ..crate::app_state::backend::ShellStatus::default()
    };
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(shell.clone());
    backend.shell_first = Some(shell.clone());
    backend.shell_after = Some(shell);
    backend.cached_session_rows = Some(vec![cached_summary("session-a", "/work/a")]);
    backend.sessions = Some(cached_page("session-a", "/work/a"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("first bootstrap");
    assert_eq!(all(&controller).session_list.host_id, "host-a");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-b".into()),
        })
        .await
        .expect("select host-b");

    // A foreground/second bootstrap re-reads the cache. The user's explicit
    // active Host is still in that cache and must outrank default/last-session
    // precedence for both the painted page and the monitor target.
    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("second bootstrap");
    assert_eq!(
        all(&controller).session_list.host_id,
        "host-b",
        "a second Bootstrap must keep the current active Host as its data target"
    );
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 2
    })
    .await;
    assert_eq!(
        backend
            .monitored_host_ids
            .lock()
            .expect("monitored host ids")
            .last(),
        Some(&vec!["host-b".to_owned()]),
        "the second Bootstrap must monitor the active Host it painted"
    );
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .last(),
        Some(&"host-b".to_owned()),
        "the second Bootstrap must wake the active Host's connection"
    );
}

#[tokio::test]
async fn bootstrap_directory_authentication_required_signs_the_shell_out() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let local = cloud_local_shell("account-a");
    backend.local_shell = Some(local.clone());
    backend.shell_after = Some(local);
    *backend.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::AuthenticationRequired);
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    // The directory read is the authoritative revocation signal on this path.
    wait_until(&controller, |controller| {
        shell(controller).cloud.account.is_none()
    })
    .await;
    let snapshot = shell(&controller);
    assert!(
        snapshot.cloud.account.is_none(),
        "a `/client/hosts` 401 signs the shell out immediately"
    );
    assert!(snapshot.cloud.current_session_id.is_none());
    assert!(
        backend
            .shell_load_options
            .lock()
            .expect("shell load options")
            .iter()
            .all(|(verify, _)| !*verify),
        "no `/client/me` fallback was used to detect the sign-out"
    );
}

#[tokio::test]
async fn bootstrap_directory_revoked_publishes_the_access_failure() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let mut local = cloud_local_shell("account-a");
    // The authoritative load cannot prove recovery either, so it must not clear
    // the retained access state.
    local.device_access = "revoked".into();
    backend.local_shell = Some(local.clone());
    backend.shell_after = Some(local);
    *backend.cloud_failure.lock().expect("cloud failure") = Some(crate::api::CoreError::Revoked);
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    wait_until(&controller, |controller| {
        shell(controller).access == AccessState::Revoked
    })
    .await;
    assert_eq!(shell(&controller).access, AccessState::Revoked);
}

#[tokio::test]
async fn a_second_bootstrap_supersedes_the_first_without_stranding_loading() {
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(paired_host_shell("host-local"));
    backend.shell_first = Some(paired_host_shell("host-first"));
    backend.shell_after = Some(paired_host_shell("host-second"));
    backend.sessions = Some(cached_page("session-second", "/work"));
    let shell_entered = Arc::new(tokio::sync::Notify::new());
    let shell_release = Arc::new(tokio::sync::Notify::new());
    backend.shell_entered = Some(Arc::clone(&shell_entered));
    backend.shell_release = Some(Arc::clone(&shell_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("first bootstrap");
    tokio::time::timeout(Duration::from_secs(5), shell_entered.notified())
        .await
        .expect("the first control branch reaches its network shell read");

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("second bootstrap");
    wait_until(&controller, |controller| {
        let snapshot = shell(controller);
        !snapshot.loading
            && snapshot
                .hosts
                .iter()
                .any(|host| host.host_id == "host-second")
    })
    .await;
    let snapshot = shell(&controller);
    assert!(
        !snapshot.loading,
        "the surviving load owns and clears the indicator"
    );
    assert!(snapshot.error.is_none());
    assert!(
        !snapshot
            .hosts
            .iter()
            .any(|host| host.host_id == "host-first"),
        "the superseded bootstrap never committed its result"
    );
    // Release the (already aborted) first branch's barrier for cleanliness.
    shell_release.notify_one();
}

#[tokio::test]
async fn load_sessions_for_sets_the_workspace_filter_and_issues_one_page() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(cached_page("session-a", "/work/a"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::LoadSessionsFor {
            host_id: "host-local".into(),
            cwd: Some("/work/a".into()),
        })
        .await
        .expect("filtered load");
    let snapshot = all(&controller).session_list;
    assert_eq!(snapshot.cwd_filter.as_deref(), Some("/work/a"));
    assert_eq!(snapshot.rows.len(), 1);
    assert_eq!(
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the filter and the page-one request share one transition"
    );
    assert_eq!(
        backend
            .session_page_cwds
            .lock()
            .expect("session page cwds")
            .as_slice(),
        &[Some("/work/a".to_owned())]
    );

    // Clearing the filter is also a single filtered request, not a reload of an
    // unfiltered page first.
    controller
        .dispatch(AppAction::LoadSessionsFor {
            host_id: "host-local".into(),
            cwd: None,
        })
        .await
        .expect("unfiltered load");
    assert_eq!(
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(
        backend
            .session_page_cwds
            .lock()
            .expect("session page cwds")
            .as_slice(),
        &[Some("/work/a".to_owned()), None]
    );
}

#[tokio::test]
async fn bootstrap_discards_a_cache_projection_superseded_by_an_identity_reset() {
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-local".into()),
        hosts: vec![cached_host("host-local")],
        ..crate::app_state::backend::ShellStatus::default()
    });
    backend.cached_session_rows = Some(vec![cached_summary("session-cached", "/work")]);
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.local_shell_entered = Some(Arc::clone(&entered));
    backend.local_shell_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    // Bootstrap Phase 1 is parked inside its local read.
    let bootstrap = tokio::spawn({
        let controller = controller.clone();
        async move { controller.dispatch(AppAction::Bootstrap).await }
    });
    tokio::time::timeout(Duration::from_secs(5), entered.notified())
        .await
        .expect("Bootstrap reaches its local read");

    // Forgetting the device retires the identity while Phase 1 is in flight.
    controller
        .dispatch(AppAction::ForgetDevice)
        .await
        .expect("forget");
    release.notify_one();
    bootstrap
        .await
        .expect("bootstrap task")
        .expect("a superseded bootstrap returns Ok without publishing");

    // The stale cache projection must not resurrect the forgotten profile.
    let snapshot = all(&controller);
    assert!(
        snapshot.shell.hosts.is_empty(),
        "a forgotten profile must not reappear from the cache projection"
    );
    assert!(snapshot.session_list.rows.is_empty());
    assert!(snapshot.shell.last_session.is_none());
}

#[tokio::test]
async fn bootstrap_skips_the_cloud_directory_for_a_standalone_profile() {
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(paired_host_shell("host-local"));
    backend.shell_first = Some(paired_host_shell("host-local"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    wait_until(&controller, |controller| {
        !shell(controller).loading && !shell(controller).hosts.is_empty()
    })
    .await;
    assert_eq!(
        backend
            .cloud_dir_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a Standalone profile has no account directory to read"
    );
    assert_eq!(shell(&controller).hosts.len(), 1);
}

#[tokio::test]
async fn resume_skips_duplicate_work_while_the_bootstrap_data_branch_is_in_flight() {
    let mut backend = BarrierBackend::new();
    // The authoritative control branch must keep the paired Host list so the
    // foreground Resume still resolves a target while the data branch is parked.
    let paired = crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        default_host: Some("host-local".into()),
        hosts: vec![cached_host("host-local")],
        ..crate::app_state::backend::ShellStatus::default()
    };
    backend.local_shell = Some(paired.clone());
    backend.shell_first = Some(paired);
    backend.cached_session_rows = Some(vec![cached_summary("session-cached", "/work")]);
    backend.sessions = Some(cached_page("session-remote", "/work"));
    let sessions_entered = Arc::new(tokio::sync::Notify::new());
    let sessions_release = Arc::new(tokio::sync::Notify::new());
    backend.sessions_entered = Some(Arc::clone(&sessions_entered));
    backend.sessions_release = Some(Arc::clone(&sessions_release));
    // The observation must settle Live after the reattach, like a real watch.
    backend.observe_live = true;
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    // The data branch owns the Host monitor and is parked in its page request.
    tokio::time::timeout(Duration::from_secs(5), sessions_entered.notified())
        .await
        .expect("the data branch reaches its page request");

    // A conversation opened and paused during the cold start still waits for a
    // foreground wake: the Bootstrap data branch never reattaches it.
    let session = SessionRef::new("host-local", "session-remote");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open conversation");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause conversation");
    // Let the paused observation task settle before the foreground wake.
    tokio::time::sleep(Duration::from_millis(50)).await;

    // A foreground resume during the cold start must not duplicate that work,
    // but it must still honor the Resume contract and reattach the paused
    // conversation once the data branch is current.
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume during bootstrap");
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one monitor start for the Host"
    );
    assert_eq!(
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one page-one query for the Host"
    );

    sessions_release.notify_one();
    wait_until(&controller, |controller| {
        all(controller)
            .session_list
            .rows
            .iter()
            .any(|row| row.session_id == "session-remote")
    })
    .await;
    // The wake must reattach the paused conversation exactly once and leave it
    // live; the bounded poll absorbs the background task handoff.
    let mut observed = (
        conversation(&controller).availability,
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
    );
    for _ in 0..100 {
        if observed
            == (
                crate::app_state::snapshot::ConversationAvailability::Live,
                2,
            )
        {
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
        observed = (
            conversation(&controller).availability,
            backend
                .observe_calls
                .load(std::sync::atomic::Ordering::SeqCst),
        );
    }
    assert_eq!(
        observed,
        (
            crate::app_state::snapshot::ConversationAvailability::Live,
            2
        ),
        "the resume must reattach the paused conversation exactly once"
    );
}

#[tokio::test]
async fn resume_restarts_the_monitor_and_reloads_the_current_host() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(cached_page("session-1", "/work"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
    });

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |controller| {
        !all(controller).session_list.rows.is_empty()
    })
    .await;
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .as_slice(),
        &["host-local".to_owned()]
    );
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

// A foreground resume is the data plane, so it monitors only the Host it
// activates — the same contract as Bootstrap. Monitoring every known Host used
// to open an empty WebSocket to every hosted-but-offline Host on each
// foreground entry.
#[tokio::test]
async fn resume_monitors_only_the_active_host() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(cached_page("session-1", "/work"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(crate::app_state::backend::ShellStatus {
            paired: true,
            signed_in: true,
            default_host: Some("host-local".into()),
            hosts: vec![cached_host("host-local"), cached_host("host-away")],
            ..crate::app_state::backend::ShellStatus::default()
        });
    });

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |controller| {
        !all(controller).session_list.rows.is_empty()
    })
    .await;

    assert_eq!(
        backend
            .monitored_host_ids
            .lock()
            .expect("monitored host ids")
            .as_slice(),
        &[vec!["host-local".to_owned()]],
        "a resume must monitor only the Host it activates"
    );
    // The offline Host is never touched by the resume data plane.
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .as_slice(),
        &["host-local".to_owned()]
    );
    assert_eq!(
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
}

#[tokio::test]
async fn network_restored_resets_every_known_host_and_is_idempotent() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(crate::app_state::backend::ShellStatus {
            paired: true,
            hosts: vec![cached_host("host-a"), cached_host("host-b")],
            ..crate::app_state::backend::ShellStatus::default()
        });
    });

    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored");
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .as_slice(),
        &["host-a".to_owned(), "host-b".to_owned()]
    );
    // Repeated dispatch is harmless: the same resets are simply idempotent.
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("repeated network restored");
    assert_eq!(
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .len(),
        4
    );
    // An empty shell has nothing to reset and is a no-op.
    controller.update_state(|state| {
        let _ = state.reset_identity();
    });
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("empty network restored");
}

#[tokio::test]
async fn network_restored_does_not_report_a_network_error_as_a_sign_out() {
    let mut backend = BarrierBackend::new();
    backend.reset_reconnect_error = Some("the network path is still down");
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(cloud_local_shell("account-a"));
    });

    let error = controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect_err("a transport failure is reported to the caller");
    assert_eq!(error.code, ErrorCode::Unavailable);
    let snapshot = shell(&controller);
    // A transport failure is not an authentication failure: the account and the
    // access state are untouched.
    assert!(
        snapshot.cloud.account.is_some(),
        "a transient transport error must not sign the shell out"
    );
    assert_ne!(snapshot.access, AccessState::Revoked);
}

/// A terminal access failure recorded by a background branch must win over an
/// authoritative shell load that was already in flight when the failure landed.
///
/// This is the iOS cold-start ordering: the control branch's shell read starts
/// first, the data branch's monitor start proves the grant revoked, and only then
/// does the (older) shell read finish. Last-commit-wins used to clear `Revoked`
/// here, making revocation detection nondeterministic.
#[tokio::test]
async fn bootstrap_revoked_data_branch_wins_over_a_control_load_started_before_it() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let local = cloud_local_shell("account-a");
    let mut healthy = local.clone();
    healthy.device_access = "ready".into();
    backend.local_shell = Some(local);
    backend.shell_first = Some(healthy);
    backend.cloud_directory = Some(Vec::new());
    backend.start_monitor_revoked = true;
    let shell_entered = Arc::new(tokio::sync::Notify::new());
    let shell_release = Arc::new(tokio::sync::Notify::new());
    backend.shell_entered = Some(Arc::clone(&shell_entered));
    backend.shell_release = Some(Arc::clone(&shell_release));
    let monitor_entered = Arc::new(tokio::sync::Notify::new());
    let monitor_release = Arc::new(tokio::sync::Notify::new());
    backend.monitor_entered = Some(Arc::clone(&monitor_entered));
    backend.monitor_release = Some(Arc::clone(&monitor_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    // The control branch's authoritative load has started and is parked.
    tokio::time::timeout(Duration::from_secs(5), shell_entered.notified())
        .await
        .expect("the control load starts");
    // The data branch is about to prove the grant revoked.
    tokio::time::timeout(Duration::from_secs(5), monitor_entered.notified())
        .await
        .expect("the data branch reaches the monitor start");
    monitor_release.notify_one();
    wait_until(&controller, |controller| {
        shell(controller).access == AccessState::Revoked
    })
    .await;

    // The older load now completes with a healthy-looking status. It started
    // before the failure, so it is not recovery evidence.
    shell_release.notify_one();
    wait_until(&controller, |controller| {
        !shell(controller).loading && shell(controller).device_access == "ready"
    })
    .await;
    assert_eq!(
        shell(&controller).access,
        AccessState::Revoked,
        "an older authoritative load must not clear a failure it predates"
    );
}

/// A later authoritative load, started after the failure, is genuine recovery
/// evidence and must clear a stale `Revoked` (no permanent revocation).
#[tokio::test]
async fn a_later_authoritative_load_recovers_a_recorded_revocation() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let mut healthy = cloud_local_shell("account-a");
    healthy.device_access = "ready".into();
    backend.shell_first = Some(healthy);
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller.update_state(|state| {
        state.shell.record_access_failure(AccessState::Revoked);
    });
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("the later load starts after the failure and may recover it");
    assert_eq!(shell(&controller).access, AccessState::None);
}

/// A data-branch revocation that lands after the control branch already applied
/// a healthy status still owns the generation's final access state.
#[tokio::test]
async fn bootstrap_revoked_data_branch_after_a_completed_healthy_control_pass_stays_revoked() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let local = cloud_local_shell("account-a");
    let mut healthy = local.clone();
    healthy.device_access = "ready".into();
    backend.local_shell = Some(local);
    backend.shell_first = Some(healthy);
    backend.cloud_directory = Some(Vec::new());
    backend.start_monitor_revoked = true;
    let monitor_entered = Arc::new(tokio::sync::Notify::new());
    let monitor_release = Arc::new(tokio::sync::Notify::new());
    backend.monitor_entered = Some(Arc::clone(&monitor_entered));
    backend.monitor_release = Some(Arc::clone(&monitor_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    tokio::time::timeout(Duration::from_secs(5), monitor_entered.notified())
        .await
        .expect("the data branch reaches the monitor start");
    // Let the healthy control pass complete first.
    wait_until(&controller, |controller| {
        shell(controller).device_access == "ready"
    })
    .await;
    monitor_release.notify_one();
    wait_until(&controller, |controller| {
        shell(controller).access == AccessState::Revoked
    })
    .await;
    assert_eq!(shell(&controller).access, AccessState::Revoked);
}

/// The same Bootstrap generation must never recover a failure recorded after it
/// started, even when that failure lands *before* the control branch's load
/// begins (the scheduling window a load-start-only fence would miss). A later,
/// separate authoritative load still recovers normally.
#[tokio::test]
async fn bootstrap_control_pass_cannot_recover_a_failure_recorded_after_its_generation_started() {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let local = cloud_local_shell("account-a");
    let mut healthy = local.clone();
    healthy.device_access = "ready".into();
    backend.local_shell = Some(local);
    backend.shell_first = Some(healthy.clone());
    backend.shell_after = Some(healthy);
    backend.cloud_directory = Some(Vec::new());
    let local_entered = Arc::new(tokio::sync::Notify::new());
    let local_release = Arc::new(tokio::sync::Notify::new());
    backend.local_shell_entered = Some(Arc::clone(&local_entered));
    backend.local_shell_release = Some(Arc::clone(&local_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    // Bootstrap captures its recovery floor, then parks in the Phase-1 local read.
    let bootstrap = tokio::spawn({
        let controller = controller.clone();
        async move { controller.dispatch(AppAction::Bootstrap).await }
    });
    tokio::time::timeout(Duration::from_secs(5), local_entered.notified())
        .await
        .expect("Bootstrap reaches its local read");

    // A concurrent background branch proves the grant revoked inside this very
    // Bootstrap generation, before its control load ever starts.
    controller.update_state(|state| {
        state.shell.record_access_failure(AccessState::Revoked);
    });
    local_release.notify_one();
    bootstrap
        .await
        .expect("bootstrap task")
        .expect("bootstrap dispatch");

    wait_until(&controller, |controller| {
        !shell(controller).loading && shell(controller).device_access == "ready"
    })
    .await;
    assert_eq!(
        shell(&controller).access,
        AccessState::Revoked,
        "this Bootstrap generation must not recover a failure recorded after it started"
    );

    // The next authoritative load (a later generation) is genuine recovery evidence.
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("a later authoritative load recovers");
    assert_eq!(shell(&controller).access, AccessState::None);
}

#[tokio::test]
async fn removing_a_standalone_host_drops_its_row_and_projects_host_facts() {
    use crate::app_state::backend::ShellStatus;

    let host = |id: &str| crate::api::HostInfo {
        host_id: id.to_owned(),
        display_name: id.to_owned(),
        online: true,
        fingerprint: "ab".repeat(32),
        ..Default::default()
    };
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(ShellStatus {
        paired: true,
        signed_in: false,
        hosts: vec![host("host-1"), host("host-2")],
        service: "standalone".to_owned(),
        access_origin: Some("https://access.standalone.test/".to_owned()),
        device_access: "ready".to_owned(),
        ..ShellStatus::default()
    });
    backend.shell_after = Some(ShellStatus {
        paired: true,
        signed_in: false,
        hosts: vec![host("host-1")],
        default_host: Some("host-1".to_owned()),
        service: "standalone".to_owned(),
        access_origin: Some("https://access.standalone.test/".to_owned()),
        device_access: "ready".to_owned(),
        ..ShellStatus::default()
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");

    let before = shell(&controller);
    assert_eq!(before.hosts.len(), 2);
    // The Host projection carries the confirmed fingerprint and the single
    // Standalone origin every row is bound through.
    for row in &before.hosts {
        assert_eq!(row.fingerprint, "ab".repeat(32));
        assert_eq!(
            row.access_origin.as_deref(),
            Some("https://access.standalone.test/")
        );
    }

    controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-2".into(),
        })
        .await
        .expect("remove one Host");
    assert_eq!(
        backend
            .removed_hosts
            .lock()
            .expect("removed hosts")
            .as_slice(),
        ["host-2".to_owned()],
        "the controller must ask Core for exactly the targeted Host"
    );
    let after = shell(&controller);
    assert_eq!(after.hosts.len(), 1);
    assert_eq!(after.hosts[0].host_id, "host-1");

    // An unknown Host is not silently accepted.
    let error = controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-9".into(),
        })
        .await
        .expect_err("unknown Host must fail");
    assert_eq!(error.code, ErrorCode::NotFound);
}

#[tokio::test]
async fn removing_the_last_standalone_host_unpairs_the_shell() {
    use crate::app_state::backend::ShellStatus;
    use crate::app_state::snapshot::AuthState;

    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(ShellStatus {
        paired: true,
        signed_in: false,
        hosts: vec![crate::api::HostInfo {
            host_id: "host-1".to_owned(),
            display_name: "Host One".to_owned(),
            online: true,
            fingerprint: "ab".repeat(32),
            ..Default::default()
        }],
        service: "standalone".to_owned(),
        access_origin: Some("https://access.standalone.test/".to_owned()),
        default_host: Some("host-1".to_owned()),
        device_access: "ready".to_owned(),
        ..ShellStatus::default()
    });
    backend.shell_after = Some(ShellStatus {
        paired: false,
        signed_in: false,
        hosts: Vec::new(),
        service: "standalone".to_owned(),
        access_origin: None,
        device_access: "unpaired".to_owned(),
        ..ShellStatus::default()
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");
    assert_eq!(shell(&controller).hosts.len(), 1);

    controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-1".into(),
        })
        .await
        .expect("remove last Host");

    let after = shell(&controller);
    assert!(after.hosts.is_empty());
    assert_eq!(after.auth, AuthState::SignedOut);
    assert!(after.default_host.is_none());
    assert!(after.active_host.is_none());
}

#[tokio::test]
async fn host_removal_is_rejected_before_the_backend_for_a_cloud_instance() {
    use crate::app_state::backend::ShellStatus;

    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.shell_first = Some(ShellStatus {
        paired: true,
        signed_in: true,
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".to_owned(),
            online: true,
            ..Default::default()
        }],
        service: "whalerein_cloud".to_owned(),
        device_access: "ready".to_owned(),
        ..ShellStatus::default()
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");

    let error = controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-cloud".into(),
        })
        .await
        .expect_err("Cloud instances cannot use per-Host removal");
    assert_eq!(error.code, ErrorCode::InvalidInput);
    assert!(
        backend
            .removed_hosts
            .lock()
            .expect("removed hosts")
            .is_empty(),
        "the backend must not be called for a Cloud instance"
    );
}

// ---------------------------------------------------------------------------
// ARCH-01 / ARCH-10: Core-owned landing, authority loss and resume reconnect
// ---------------------------------------------------------------------------

/// Seed one controller with a paired Host and an open conversation on
/// `session_host`, returning it for the resume/network tests.
fn paused_conversation_controller(
    shell: crate::app_state::backend::ShellStatus,
    session_host: &str,
    session_id: &str,
) -> (AppController, Arc<BarrierBackend>, SessionRef) {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    controller.update_state(|state| {
        state.shell.apply(shell);
        let token = state.session_list.begin_load(session_host);
        state.session_list.apply_page(
            token,
            session_host,
            &cached_page(session_id, "/work"),
            &std::collections::HashMap::new(),
            &[],
            false,
        );
    });
    let session = SessionRef::new(session_host, session_id);
    (controller, backend, session)
}

#[tokio::test]
async fn resume_reattaches_the_paused_open_conversation() {
    let (controller, _) = scenario_controller("conversation.running-tools");
    let before = conversation(&controller);
    let session = before
        .session
        .clone()
        .expect("scenario seeds a conversation");
    let timeline = before.timeline.len();
    assert!(!before.timeline.is_empty());

    // Backgrounding pauses the observation without clearing the transcript.
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");
    let paused = conversation(&controller);
    assert_eq!(
        paused.availability,
        crate::app_state::snapshot::ConversationAvailability::Reconnecting
    );
    assert_eq!(paused.timeline.len(), timeline);

    // Foreground resume reattaches the same observation in Core.
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |controller| {
        let conv = conversation(controller);
        conv.session.as_ref() == Some(&session)
            && conv.availability == crate::app_state::snapshot::ConversationAvailability::Live
            && conv.watch.live
    })
    .await;
    let resumed = conversation(&controller);
    assert_eq!(resumed.session.as_ref(), Some(&session));
    assert_eq!(
        resumed.timeline.len(),
        timeline,
        "a resume reattach must not clear the timeline"
    );
}

#[tokio::test]
async fn resume_reconnects_the_open_conversation_before_the_session_list_finishes() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(cached_page("session-1", "/work"));
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.sessions_entered = Some(Arc::clone(&entered));
    backend.sessions_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone() as Arc<dyn CoreBackend>);
    let session = SessionRef::new("host-local", "session-1");
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
        let token = state.session_list.begin_load("host-local");
        state.session_list.apply_page(
            token,
            "host-local",
            &cached_page("session-1", "/work"),
            &std::collections::HashMap::new(),
            &[],
            false,
        );
        state.conversation.open(&session);
        state.conversation.pause();
    });

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");

    // The session list is now blocked inside its first page read. The open
    // conversation must already have been handed to the backend instead of
    // waiting for that read.
    tokio::time::timeout(Duration::from_secs(2), entered.notified())
        .await
        .expect("the resume must still start the session list");
    let reattached = tokio::time::timeout(Duration::from_secs(2), async {
        while backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 0
        {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await;
    assert!(
        reattached.is_ok(),
        "WatchSession must start while ListSessions is still in flight"
    );

    release.notify_waiters();
    wait_until(&controller, |controller| {
        !all(controller).session_list.rows.is_empty()
    })
    .await;
}

#[tokio::test]
async fn resume_without_a_paused_conversation_opens_nothing() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
    });
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a resume with no open conversation must not start an observation"
    );
}

#[tokio::test]
async fn resume_does_not_reattach_a_conversation_paused_for_another_host() {
    let shell = crate::app_state::backend::ShellStatus {
        paired: true,
        default_host: Some("host-a".into()),
        hosts: vec![cached_host("host-a"), cached_host("host-b")],
        ..crate::app_state::backend::ShellStatus::default()
    };
    let (controller, backend, session) =
        paused_conversation_controller(shell, "host-b", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");

    // Resume targets the default Host (`host-a`), not the paused conversation's
    // Host, so the paused session stays suspended.
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a conversation paused for another Host must not be reattached"
    );
    assert_eq!(
        conversation(&controller).session.as_ref(),
        Some(&session),
        "the paused conversation keeps its identity"
    );
}

#[tokio::test]
async fn resume_reattaches_the_user_selected_active_host_over_default_host() {
    let shell = crate::app_state::backend::ShellStatus {
        paired: true,
        default_host: Some("host-a".into()),
        hosts: vec![cached_host("host-a"), cached_host("host-b")],
        ..crate::app_state::backend::ShellStatus::default()
    };
    let (controller, backend, session) =
        paused_conversation_controller(shell, "host-b", "session-b");
    // User switches away from default_host ("host-a") to "host-b", opens a
    // conversation there, backgrounds the app, and returns to the foreground.
    controller
        .dispatch(AppAction::SetActiveHost {
            host_id: Some("host-b".into()),
        })
        .await
        .expect("select host-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 2
    })
    .await;
    assert_eq!(
        backend
            .monitored_host_ids
            .lock()
            .expect("monitored host ids")
            .as_slice(),
        &[vec!["host-b".to_owned()]],
        "resume must monitor the user's active Host instead of reverting to default_host"
    );
    assert_eq!(
        all(&controller).session_list.host_id,
        "host-b",
        "resume must reload the active Host's session list"
    );
}

#[tokio::test]
async fn network_restored_reattaches_the_paused_open_conversation() {
    let (controller, backend, session) =
        paused_conversation_controller(paired_host_shell("host-local"), "host-local", "session-a");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause");

    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored");
    wait_until(&controller, |_| {
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 2
    })
    .await;
    // A repeated callback is idempotent: no third observation while the
    // reattached one owns the slot.
    let observe_calls = backend
        .observe_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("repeated network restored");
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            <= observe_calls + 1,
        "repeated network recovery must not open duplicate observations"
    );
    assert_eq!(conversation(&controller).session.as_ref(), Some(&session));
}

// A second foreground Resume must not abort a first Resume that is already
// parked in `start_host_monitor` after stopping the previous monitor, even when
// a cold-start data branch is in flight: `begin_resume` aborts the previous
// task, so the dedupe decision has to be made before it.
#[tokio::test]
async fn a_second_resume_does_not_abandon_the_in_flight_monitor_start() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    backend.sessions = Some(cached_page("session-1", "/work"));
    let monitor_entered = Arc::new(tokio::sync::Notify::new());
    let monitor_release = Arc::new(tokio::sync::Notify::new());
    backend.monitor_entered = Some(Arc::clone(&monitor_entered));
    backend.monitor_release = Some(Arc::clone(&monitor_release));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| state.shell.apply(paired_host_shell("host-local")));

    let session = SessionRef::new("host-local", "session-1");
    controller
        .dispatch(AppAction::OpenConversation { session })
        .await
        .expect("open conversation");
    wait_until(&controller, |controller| {
        conversation(controller).availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;
    controller
        .dispatch(AppAction::PauseConversation)
        .await
        .expect("pause conversation");

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("first resume");
    tokio::time::timeout(Duration::from_secs(5), monitor_entered.notified())
        .await
        .expect("the first resume reaches its monitor start");

    // The cold-start data branch is in flight for the same Host (the window
    // before `register_resume`). A second Resume must leave the first task
    // alone: it is the only owner of the Host monitor right now.
    let generation = controller.shared.begin_bootstrap();
    let (hold_tx, hold_rx) = tokio::sync::oneshot::channel::<()>();
    let parked = tokio::spawn(async move {
        let _ = hold_rx.await;
    });
    controller.shared.register_bootstrap_branch(
        generation,
        parked,
        true,
        Some("host-local".to_owned()),
    );

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("second resume");
    monitor_release.notify_one();

    let monitor_running = |controller: &AppController| {
        controller
            .shared
            .host_monitor
            .lock()
            .expect("host monitor")
            .as_ref()
            .is_some_and(|task| !task.is_finished())
    };
    let mut running = false;
    for _ in 0..200 {
        if monitor_running(&controller) {
            running = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    drop(hold_tx);
    assert!(
        running,
        "the second Resume abandoned the in-flight monitor start"
    );
    wait_until(&controller, |controller| {
        conversation(controller).availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;
}

// A Host that keeps dropping the watch without an error must not be reattached
// once per `Connected` snapshot: repeated same-state snapshots are not
// transitions. Recovery uses the bounded retry scheduled by the watch end, so
// one reattach happens even while the Host stays connected.
#[tokio::test]
async fn repeated_connected_snapshots_do_not_storm_the_conversation_reconnect() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    backend
        .observe_flaps
        .store(true, std::sync::atomic::Ordering::SeqCst);
    backend.sessions = Some(cached_page("session-1", "/work"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| state.shell.apply(paired_host_shell("host-local")));

    // Start the monitor and settle the Host on Connected before opening the
    // conversation, so later snapshots are same-state, not transitions.
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    backend.push_connection_state("host-local", crate::api::ConnectionState::Connected);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let session = SessionRef::new("host-local", "session-1");
    controller
        .dispatch(AppAction::OpenConversation { session })
        .await
        .expect("open conversation");
    // The watch ends without an error, leaving the conversation recoverable.
    wait_until(&controller, |controller| {
        conversation(controller).watch.ended
    })
    .await;
    assert_eq!(
        conversation(&controller).availability,
        crate::app_state::snapshot::ConversationAvailability::HostOffline
    );
    let observed = backend
        .observe_calls
        .load(std::sync::atomic::Ordering::SeqCst);

    // Five identical Connected snapshots are not reconnection transitions.
    for _ in 0..5 {
        backend.push_connection_state("host-local", crate::api::ConnectionState::Connected);
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            <= observed + 1,
        "repeated Connected snapshots reattached the conversation per snapshot"
    );

    // Once the Host stops closing the watch, the bounded retry recovers without
    // any connection transition.
    backend
        .observe_flaps
        .store(false, std::sync::atomic::Ordering::SeqCst);
    wait_until(&controller, |controller| {
        conversation(controller).availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;
}

// A Host that keeps closing the watch without an error must not be retried
// forever at a fixed interval: retries back off and stop after a bounded number
// of attempts, while a real connection transition still recovers.
#[tokio::test]
async fn repeated_bare_watch_ends_back_off_instead_of_storming() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    backend
        .observe_flaps
        .store(true, std::sync::atomic::Ordering::SeqCst);
    backend.sessions = Some(cached_page("session-1", "/work"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| state.shell.apply(paired_host_shell("host-local")));

    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;
    backend.push_connection_state("host-local", crate::api::ConnectionState::Connected);
    tokio::time::sleep(Duration::from_millis(20)).await;

    let session = SessionRef::new("host-local", "session-1");
    controller
        .dispatch(AppAction::OpenConversation { session })
        .await
        .expect("open conversation");
    wait_until(&controller, |controller| {
        conversation(controller).watch.ended
    })
    .await;
    assert_eq!(
        conversation(&controller).availability,
        crate::app_state::snapshot::ConversationAvailability::HostOffline
    );

    let base = backend.observe_times.lock().expect("observe times").len();
    tokio::time::sleep(Duration::from_millis(2200)).await;
    let times = backend.observe_times.lock().expect("observe times").clone();
    let retries: Vec<std::time::Instant> = times.into_iter().skip(base).collect();
    assert!(
        retries.len() <= 3,
        "an unbroken flapping watch retried {} times in 2.2 s: {:?}",
        retries.len(),
        retries
    );
    if retries.len() >= 2 {
        let first_gap = retries[1].duration_since(retries[0]);
        if retries.len() >= 3 {
            let second_gap = retries[2].duration_since(retries[1]);
            assert!(
                second_gap > first_gap + Duration::from_millis(300),
                "retries did not back off: first gap {first_gap:?}, second gap {second_gap:?}"
            );
        }
    }
}

#[tokio::test]
async fn a_rebuilt_controller_has_no_paused_conversation_to_reattach() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(backend.clone());
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
    });
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored");
    wait_until(&controller, |_| {
        backend
            .reset_reconnect_hosts
            .lock()
            .expect("reset reconnect hosts")
            .len()
            >= 2
    })
    .await;
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a Core without a paused conversation must not start an observation"
    );
}

// A bare observation-stream end carries no error: it is a transient Host
// restart or link blip, not a terminal state. It must stay recoverable so the
// monitor's next `Connected` transition reattaches it without a manual
// reconnect.
#[tokio::test]
async fn a_bare_watch_end_recovers_when_the_host_connection_returns() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    backend.sessions = Some(cached_page("session-1", "/work"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
    });

    // Resume starts the Host monitor that owns the recovery hook.
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("resume");
    wait_until(&controller, |_| {
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;

    let session = SessionRef::new("host-local", "session-1");
    controller
        .dispatch(AppAction::OpenConversation { session })
        .await
        .expect("open conversation");
    wait_until(&controller, |controller| {
        conversation(controller).availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );

    // The Host drops the watch while the monitor still sees it connected.
    backend.end_observations();
    wait_until(&controller, |controller| {
        conversation(controller).watch.ended
    })
    .await;
    assert_eq!(
        conversation(&controller).availability,
        crate::app_state::snapshot::ConversationAvailability::HostOffline,
        "a bare watch end must stay recoverable instead of terminal"
    );

    // The transport blips and comes back: the Connected hook reattaches.
    backend.push_connection_state("host-local", crate::api::ConnectionState::Disconnected);
    backend.push_connection_state("host-local", crate::api::ConnectionState::Connected);
    wait_until(&controller, |controller| {
        conversation(controller).availability
            == crate::app_state::snapshot::ConversationAvailability::Live
    })
    .await;
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "the recovered connection must reattach the conversation exactly once"
    );
}

#[tokio::test]
async fn resume_and_network_restored_are_noops_without_an_identity() {
    // A signed-out Cloud shell has nothing to resume.
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller.update_state(|state| {
        state.shell.apply(crate::app_state::backend::ShellStatus {
            service: "whalerein_cloud".into(),
            ..crate::app_state::backend::ShellStatus::default()
        });
    });
    controller
        .dispatch(AppAction::Resume)
        .await
        .expect("signed-out resume");
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("signed-out network restored");
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "a signed-out Cloud shell starts no Host work"
    );
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
}

#[tokio::test]
async fn a_host_authority_loss_schedules_one_background_shell_refresh() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host-local"));
    backend.shell_after = Some(crate::app_state::backend::ShellStatus::default());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-local"));
    });
    // Consume the first authoritative read so the authority-loss refresh sees
    // the post-revocation status.
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("initial shell");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-local".into()],
        })
        .await
        .expect("monitor");

    backend.push_connection_state("host-local", crate::api::ConnectionState::Connected);
    wait_until(&controller, |controller| {
        !shell(controller).hosts.is_empty()
    })
    .await;

    // A terminal authority-loss transition schedules the background refresh
    // that removes the Host without any shell callback.
    backend.push_connection_code(
        "host-local",
        crate::api::ConnectionState::Offline,
        Some("revoked"),
    );
    backend.push_connection_code(
        "host-local",
        crate::api::ConnectionState::Offline,
        Some("revoked"),
    );
    wait_until(&controller, |controller| shell(controller).hosts.is_empty()).await;
    assert_eq!(
        backend
            .shell_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "one explicit load plus exactly one authority-loss refresh"
    );
    assert!(
        shell(&controller).landing
            != crate::app_state::snapshot::ShellLandingState::Paired {
                active_host_id: "host-local".into(),
                landing_session: None,
            },
        "the authoritative refresh replaces the paired landing"
    );
}

// -- Remote push / Live Activity registration projection -------------------

fn push_preferences() -> crate::app_state::snapshot::PushPreferences {
    crate::app_state::snapshot::PushPreferences {
        alerts_enabled: true,
        approvals_enabled: true,
        completion_enabled: true,
        live_activities_enabled: true,
    }
}

async fn set_scenario_push_registration(controller: &AppController) {
    controller
        .dispatch(AppAction::SetPushRegistration {
            platform: crate::app_state::snapshot::PushPlatform::Ios,
            bundle_id: "com.whalerein.ios".to_owned(),
            environment: crate::app_state::snapshot::PushEnvironment::Sandbox,
            device_token: Some("0011aabbccddeeff0011aabbccddeeff".to_owned()),
            push_to_start_token: Some("eeff00112233eeff00112233eeff00112233".to_owned()),
            preferences: push_preferences(),
        })
        .await
        .expect("registration dispatch");
}

#[tokio::test]
async fn push_registration_action_projects_presence_without_tokens() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;

    let push = shell(&controller).push;
    assert!(push.registration_ready);
    assert!(!push.sync_pending);
    let registration = push.registration.expect("registration projection");
    assert_eq!(
        registration.platform,
        crate::app_state::snapshot::PushPlatform::Ios
    );
    assert_eq!(
        registration.environment,
        crate::app_state::snapshot::PushEnvironment::Sandbox
    );
    assert_eq!(registration.bundle_id, "com.whalerein.ios");
    assert!(registration.has_device_token);
    assert!(registration.has_push_to_start_token);
    assert_eq!(registration.device_token_fingerprint, "scenario0");
    assert_eq!(registration.preferences, push_preferences());
    assert_eq!(backend.push_sync_attempts(), 1);

    // The token never appears in the shell JSON projection.
    let rendered = serde_json::to_string(&all(&controller)).expect("snapshot json");
    assert!(!rendered.contains("0011aabbccddeeff0011aabbccddeeff"));
    assert!(!rendered.contains("eeff00112233eeff00112233eeff00112233"));
}

#[tokio::test]
async fn clear_push_registration_action_drops_the_projection() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;
    assert!(shell(&controller).push.registration.is_some());

    controller
        .dispatch(AppAction::ClearPushRegistration)
        .await
        .expect("clear dispatch");
    let push = shell(&controller).push;
    assert!(push.registration.is_none());
    assert!(!push.registration_ready);
    assert_eq!(backend.push_sync_attempts(), 2);
}

#[tokio::test]
async fn live_activity_registration_action_binds_and_unbinds() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    let session = crate::app_state::snapshot::SessionRef::new("host-local", "session-ready");
    controller
        .dispatch(AppAction::SetLiveActivityRegistration {
            session: session.clone(),
            route_key: "a".repeat(32),
            activity_token: Some("aabbccddaabbccddaabbccddaabbccdd".to_owned()),
            started_at_unix_ms: 1_700_000_400_000,
        })
        .await
        .expect("bind dispatch");
    let live = shell(&controller).push.live_activity.expect("binding");
    assert_eq!(live.host_id, "host-local");
    assert_eq!(live.route_key, "a".repeat(32));
    assert!(live.has_activity_token);
    assert_eq!(live.started_at_unix_ms, 1_700_000_400_000);

    controller
        .dispatch(AppAction::SetLiveActivityRegistration {
            session,
            route_key: "a".repeat(32),
            activity_token: None,
            started_at_unix_ms: 0,
        })
        .await
        .expect("unbind dispatch");
    assert!(shell(&controller).push.live_activity.is_none());
    assert_eq!(backend.push_sync_attempts(), 2);
}

#[tokio::test]
async fn identity_reset_cleans_the_push_registration() {
    let (controller, backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;
    assert!(shell(&controller).push.registration.is_some());

    controller
        .dispatch(AppAction::RevokeDevice)
        .await
        .expect("revoke dispatch");
    assert_eq!(backend.push_cleanups(), 1);
    assert!(shell(&controller).push.registration.is_none());
}

#[tokio::test]
async fn cloud_sign_out_drops_the_push_projection() {
    let (controller, _backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;
    assert!(shell(&controller).push.registration.is_some());

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("sign-out dispatch");
    assert!(
        shell(&controller).push.registration.is_none(),
        "a signed-out shell must not project a remote registration"
    );
}

#[tokio::test]
async fn revoking_the_current_account_session_drops_the_push_projection() {
    let (controller, _backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;
    assert!(shell(&controller).push.registration_ready);

    controller
        .dispatch(AppAction::CloudRevokeSession {
            session_id: "session-scenario".to_owned(),
        })
        .await
        .expect("revoke dispatch");
    assert!(
        shell(&controller).push.registration.is_none(),
        "revoking the session this installation holds signs it out and drops the push projection"
    );
    assert!(!shell(&controller).push.registration_ready);
}

#[tokio::test]
async fn revoking_another_account_session_keeps_the_push_projection() {
    let (controller, _backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;

    controller
        .dispatch(AppAction::CloudRevokeSession {
            session_id: "session-other".to_owned(),
        })
        .await
        .expect("revoke dispatch");
    assert!(
        shell(&controller).push.registration.is_some(),
        "revoking a sibling session leaves this installation's registration in place"
    );
    assert!(shell(&controller).push.registration_ready);
}

#[tokio::test]
async fn revoking_all_account_sessions_drops_the_push_projection() {
    let (controller, _backend) = scenario_controller("conversation.idle-ready");
    set_scenario_push_registration(&controller).await;

    controller
        .dispatch(AppAction::CloudRevokeAllSessions)
        .await
        .expect("revoke-all dispatch");
    assert!(
        shell(&controller).push.registration.is_none(),
        "a bulk sign-out reclaims the workspace's push surface"
    );
    assert!(!shell(&controller).push.registration_ready);
}

#[tokio::test]
async fn cloud_account_switch_drops_in_flight_create_session_row_and_state() {
    let account = crate::app_state::scenario::scenario_cloud_account();
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(cloud_shell_status(account.clone()));
    *backend.cloud_account.lock().expect("cloud account") = Some(account);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("cloud shell");

    let controller_create = Arc::clone(&controller);
    let create_task = tokio::spawn(async move {
        controller_create
            .dispatch(AppAction::CreateSession {
                host_id: "host-cloud".into(),
                request: crate::app_state::snapshot::SessionCreateRequest {
                    cwd: Some("/tmp/old-account".into()),
                    workspace_id: None,
                    agent_preset: None,
                    preferred_session_id: None,
                    instance_id: None,
                },
            })
            .await
    });

    backend.create_entered.notified().await;

    // Switch Cloud account (sign out advances cloud_account_generation).
    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("cloud sign out");

    backend.create_release.notify_one();
    create_task
        .await
        .expect("join create")
        .expect("create finishes");

    let sessions = controller.snapshot(StoreScope::SessionList);
    let StoreSnapshot::SessionList(list) = sessions else {
        panic!("expected SessionList snapshot");
    };
    assert!(
        !list
            .rows
            .iter()
            .any(|row| row.session_id == "created-on-host-cloud"),
        "a create started before a Cloud account change must not insert a row into the new account"
    );
    let management = controller.snapshot(StoreScope::SessionManagement);
    let StoreSnapshot::SessionManagement(mgmt) = management else {
        panic!("expected SessionManagement snapshot");
    };
    assert_ne!(
        mgmt.create.session_id.as_deref(),
        Some("created-on-host-cloud"),
        "a create started before a Cloud account change must not apply to the new account"
    );
}

#[tokio::test]
async fn open_conversation_hydrates_persisted_session_model_and_reports_loading_when_uncached() {
    let backend = Arc::new(BarrierBackend::new());
    let persisted = crate::api::SessionModel {
        pending: None,
        last_used: None,
        default_selection: None,
        default_is_fallback: false,
        next: Some(crate::api::ModelChoice {
            provider: "openai".into(),
            model: "gpt-5".into(),
            effort: Some("high".into()),
        }),
        pending_known: true,
    };
    backend
        .session_models
        .lock()
        .expect("session models")
        .push_back(Ok(persisted.clone()));

    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("h1", "s-cached");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open uncached session");

    let initial = all(&controller).session_management;
    assert_eq!(
        initial.model_badge_state,
        crate::app_state::snapshot::ModelBadgeState::Loading,
        "opening an uncached session must report Loading rather than Unselected"
    );
    assert!(initial.effective_model.is_none());

    controller
        .dispatch(AppAction::LoadSessionModel {
            session: session.clone(),
        })
        .await
        .expect("load session model");

    let loaded = all(&controller).session_management;
    assert_eq!(
        loaded.model_badge_state,
        crate::app_state::snapshot::ModelBadgeState::Known
    );
    assert_eq!(
        loaded.effective_model.as_ref().map(|m| m.model.as_str()),
        Some("gpt-5")
    );
    assert_eq!(
        backend
            .cached_session_models
            .lock()
            .expect("cached session models")
            .get(&("h1".to_owned(), "s-cached".to_owned())),
        Some(&persisted),
        "loading a live session model must persist it to local cache"
    );

    // Cold-start a fresh controller against the same persisted backend cache.
    let reopened = AppController::new(backend.clone());
    reopened
        .dispatch(AppAction::OpenConversation { session })
        .await
        .expect("reopen cached session");

    let hydrated = all(&reopened).session_management;
    assert_eq!(
        hydrated.model_badge_state,
        crate::app_state::snapshot::ModelBadgeState::Known,
        "reopening a previously loaded session must immediately show Known from local cache"
    );
    assert_eq!(
        hydrated.effective_model.as_ref().map(|m| m.model.as_str()),
        Some("gpt-5")
    );
}

#[tokio::test]
async fn automatic_attachment_prefetch_follows_the_network_tier_budget() {
    use crate::app_state::action::NetworkTier;
    use crate::app_state::snapshot::TransferOrigin;
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let dir = std::env::temp_dir().join(format!(
        "whalerein-attachment-policy-{}",
        crate::util::random_id(8)
    ));
    let backend =
        Arc::new(ScenarioBackend::new(scenario.clone()).with_attachment_cache_dir(dir.clone()));
    let controller = AppController::with_parts(
        backend.clone(),
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    let ensure = |cache_key: &str, reference: &str, size: u64, tier: NetworkTier, manual: bool| {
        AppAction::EnsureAttachmentCached {
            session: session.clone(),
            cache_key: cache_key.to_owned(),
            attachment_ref: reference.to_owned(),
            media_type: "image/png".to_owned(),
            name: format!("{cache_key}.png"),
            size,
            network_tier: tier,
            manual,
        }
    };
    // Wi-Fi, inside the 10 MiB budget: automatic fetch.
    controller
        .dispatch(ensure(
            "small",
            "ref-small",
            1024,
            NetworkTier::Unconstrained,
            false,
        ))
        .await
        .expect("automatic prefetch");
    wait_until(&controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .iter()
            .any(|transfer| {
                transfer.cache_key == "small" && transfer.state == TransferState::Completed
            })
    })
    .await;
    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| transfer.cache_key == "small")
        .expect("transfer");
    assert_eq!(transfer.origin, TransferOrigin::Auto);
    assert!(transfer.verified);
    assert!(
        backend
            .cached_attachment_rows()
            .iter()
            .any(|row| row.cache_key == "small"),
        "a verified commit must be persisted through the backend"
    );

    // Cellular and over 2 MiB: a manual-download capsule instead of bytes.
    controller
        .dispatch(ensure(
            "big",
            "ref-big",
            5 * 1024 * 1024,
            NetworkTier::Constrained,
            false,
        ))
        .await
        .expect("tier refusal");
    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| transfer.cache_key == "big")
        .expect("placeholder");
    assert_eq!(transfer.state, TransferState::NeedsManualDownload);

    // An explicit tap promotes the placeholder and downloads it.
    controller
        .dispatch(ensure(
            "big",
            "ref-big-2",
            5 * 1024 * 1024,
            NetworkTier::Constrained,
            true,
        ))
        .await
        .expect("manual download");
    wait_until(&controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .iter()
            .any(|transfer| {
                transfer.cache_key == "big" && transfer.state == TransferState::Completed
            })
    })
    .await;
    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| transfer.cache_key == "big")
        .expect("transfer");
    assert_eq!(transfer.origin, TransferOrigin::Manual);
    assert_eq!(
        transfer.attachment_ref, "ref-big-2",
        "a pending download must use the freshest occurrence handle"
    );

    // Over the Wi-Fi budget as well, and an unknown size: both stay manual.
    controller
        .dispatch(ensure(
            "huge",
            "ref-huge",
            15 * 1024 * 1024,
            NetworkTier::Unconstrained,
            false,
        ))
        .await
        .expect("oversize refusal");
    controller
        .dispatch(ensure(
            "unknown",
            "ref-unknown",
            0,
            NetworkTier::Unconstrained,
            false,
        ))
        .await
        .expect("unknown size refusal");
    let transfers = all(&controller).attachments.transfers;
    for key in ["huge", "unknown"] {
        assert_eq!(
            transfers
                .iter()
                .find(|transfer| transfer.cache_key == key)
                .map(|transfer| transfer.state),
            Some(TransferState::NeedsManualDownload),
            "{key} should wait for an explicit tap"
        );
    }
    // Repeated requests for the same content never duplicate the transfer.
    let before = all(&controller).attachments.transfers.len();
    controller
        .dispatch(ensure(
            "small",
            "ref-small-latest",
            1024,
            NetworkTier::Unconstrained,
            false,
        ))
        .await
        .expect("idempotent request");
    assert_eq!(
        all(&controller).attachments.transfers.len(),
        before,
        "a cache hit must not add a transfer"
    );
}

#[tokio::test]
async fn debug_inline_image_scenario_materializes_png_and_hydrates_the_block() {
    use crate::app_state::action::NetworkTier;
    let dir = std::env::temp_dir().join(format!(
        "whalerein-inline-images-{}",
        crate::util::random_id(8)
    ));
    let controller = AppController::for_scenario_with_attachment_cache(
        "conversation.inline-images",
        Some(dir.clone()),
    )
    .expect("inline image scenario");
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open scenario conversation");

    let hydration = |controller: &AppController| -> Option<String> {
        all(controller)
            .conversation
            .timeline
            .into_iter()
            .flat_map(|item| item.blocks)
            .find_map(|block| match block.payload {
                crate::app_state::snapshot::BlockPayload::Attachment {
                    cache_key,
                    local_path,
                    ..
                } if cache_key == "cache-att-inline-1" => local_path,
                _ => None,
            })
    };
    assert_eq!(hydration(&controller), None, "no bytes cached yet");

    controller
        .dispatch(AppAction::EnsureAttachmentCached {
            session: session.clone(),
            cache_key: "cache-att-inline-1".to_owned(),
            attachment_ref: "att-inline-1".to_owned(),
            media_type: "image/png".to_owned(),
            name: "run-0.png".to_owned(),
            size: 81,
            network_tier: NetworkTier::Unconstrained,
            manual: false,
        })
        .await
        .expect("ensure inline image");
    wait_until(&controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .iter()
            .any(|transfer| {
                transfer.cache_key == "cache-att-inline-1"
                    && transfer.state == TransferState::Completed
            })
    })
    .await;

    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| transfer.cache_key == "cache-att-inline-1")
        .expect("transfer");
    let path = transfer.local_path.expect("verified local path");
    let bytes = std::fs::read(&path).expect("materialized fixture bytes");
    assert_eq!(&bytes[..8], b"\x89PNG\r\n\x1a\n");
    assert_eq!(
        hydration(&controller),
        Some(path.clone()),
        "the committed copy must hydrate the block local path"
    );
    assert!(
        std::path::Path::new(&path).starts_with(dir.as_path()),
        "bytes live in the supplied cache directory"
    );
}

#[tokio::test]
async fn cancelling_a_queued_viewport_prefetch_keeps_manual_requests() {
    let (controller, _) = scenario_controller("conversation.idle-ready");
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::CancelQueuedAutoAttachment {
            session,
            cache_key: "missing".to_owned(),
        })
        .await
        .expect("cancel is idempotent");
}

#[tokio::test]
async fn cancelling_a_cached_download_by_occurrence_ref_aborts_the_inflight_task() {
    use crate::app_state::action::NetworkTier;
    let dir = std::env::temp_dir().join(format!(
        "whalerein-cancel-cached-{}",
        crate::util::random_id(8)
    ));
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    backend.attachment_cache_dir = Some(dir);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-a");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");

    controller
        .dispatch(AppAction::EnsureAttachmentCached {
            session: session.clone(),
            cache_key: "stable-cache-key".to_owned(),
            attachment_ref: "occ-ref-1".to_owned(),
            media_type: "image/png".to_owned(),
            name: "demo.png".to_owned(),
            size: 12,
            network_tier: NetworkTier::Unconstrained,
            manual: true,
        })
        .await
        .expect("ensure");
    wait_until(&controller, |_| {
        backend
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;

    controller
        .dispatch(AppAction::CancelAttachment {
            session: session.clone(),
            attachment_ref: "occ-ref-1".to_owned(),
        })
        .await
        .expect("cancel by occurrence ref");
    backend.download_release.notify_waiters();
    // Wait until the cancelled task releases its slot and finishes settling.
    tokio::time::sleep(Duration::from_millis(40)).await;

    let transfer = all(&controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| transfer.cache_key == "stable-cache-key")
        .expect("transfer");
    assert_eq!(transfer.state, TransferState::Cancelled);
    assert!(
        transfer.local_path.is_none(),
        "an aborted cached download must not commit a local copy"
    );
}

#[tokio::test]
async fn composer_text_updates_apply_in_dispatch_order() {
    let mut backend = BarrierBackend::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.caps_entered = Some(Arc::clone(&entered));
    backend.caps_release = Some(Arc::clone(&release));
    let controller = AppController::new(Arc::new(backend));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));

    let first_wait = entered.notified();
    tokio::pin!(first_wait);
    let first = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@sr".to_owned(),
                    cursor_utf16: 3,
                })
                .await
        })
    };
    // The older keystroke is now paused at the Host capability round trip.
    first_wait.as_mut().await;

    let second = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@src ".to_owned(),
                    cursor_utf16: 5,
                })
                .await
        })
    };
    second
        .await
        .expect("second dispatch")
        .expect("second apply");
    assert_eq!(conversation(&controller).draft.as_deref(), Some("@src "));

    // Releasing the held, older update must not roll the composer back.
    release.notify_waiters();
    first.await.expect("first dispatch").expect("first apply");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("@src "),
        "a delayed composer update must not overwrite newer text"
    );
}

#[tokio::test]
async fn plain_composer_typing_does_not_probe_host_capabilities() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));

    for (text, cursor) in [("h", 1), ("he", 2), ("hel", 3)] {
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: text.to_owned(),
                cursor_utf16: cursor,
            })
            .await
            .expect("plain typing");
    }
    assert_eq!(conversation(&controller).draft.as_deref(), Some("hel"));
    assert_eq!(
        backend.caps_calls.load(std::sync::atomic::Ordering::SeqCst),
        0,
        "plain text typing must not issue a Host capability round trip per keystroke"
    );
}

#[tokio::test]
async fn a_stale_generation_settle_releases_one_download_slot() {
    use crate::app_state::action::NetworkTier;
    use crate::app_state::snapshot::TransferOrigin;

    let mut backend = BarrierBackend::new();
    let dir = std::env::temp_dir().join(format!(
        "whalerein-slot-accounting-{}",
        crate::util::random_id(8)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    backend.attachment_cache_dir = Some(dir);
    let gates: Vec<_> = (0..4)
        .map(|_| Arc::new(tokio::sync::Notify::new()))
        .collect();
    backend.download_gates = std::sync::Mutex::new(gates.iter().cloned().collect());
    let backend = Arc::new(backend);
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    let ensure = |key: &str| AppAction::EnsureAttachmentCached {
        session: session.clone(),
        cache_key: key.to_owned(),
        attachment_ref: key.to_owned(),
        media_type: "image/png".to_owned(),
        name: format!("{key}.png"),
        size: 1024,
        network_tier: NetworkTier::Unconstrained,
        manual: true,
    };
    for key in ["a", "b", "c", "d"] {
        controller.dispatch(ensure(key)).await.expect("ensure");
    }
    wait_until(&controller, |_| {
        backend
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 4
    })
    .await;

    // Restart key `a`: cancel the running transfer, open a new generation and
    // drop the queued retry so the pump has nothing to dispatch when the stale
    // task settles. Its commit sees a stale generation and must release one
    // slot, not two.
    controller.shared.update(|state| {
        state.attachments.cancel(&session, "a");
        state.attachments.begin_cached_download(
            &session,
            "a",
            "a",
            "a.png",
            "image/png",
            TransferOrigin::Manual,
        );
        state.attachments.cancel(&session, "a");
    });
    gates[0].notify_one();
    let key_a = (session.clone(), "a".to_owned());
    wait_until(&controller, |controller| {
        !controller
            .shared
            .downloads
            .lock()
            .expect("downloads")
            .contains_key(&key_a)
    })
    .await;
    let running = controller
        .shared
        .update(|state| state.attachments.running_count());
    assert_eq!(
        running, 3,
        "one stale settle must release exactly one of the four dispatch slots"
    );
}

#[tokio::test]
async fn photo_send_keeps_session_running_across_close_and_reopen_while_in_flight() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-20261231.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");

    let backend = Arc::new(BarrierBackend::new());
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "Camera-20261231.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 15,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        })
        .await
        .expect("stage photo");

    let send_task = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SendMessage {
                    text: String::new(),
                    delivery: AppDeliveryChoice::Send,
                })
                .await
        })
    };
    backend.send_entered.notified().await;

    let StoreSnapshot::SessionList(list) = controller.snapshot(StoreScope::SessionList) else {
        panic!("expected session list snapshot");
    };
    let list_row = list
        .rows
        .into_iter()
        .find(|row| row.session_id == "session-idle")
        .expect("session row");
    assert!(
        list_row.running,
        "in-flight photo send must immediately mark session running"
    );
    assert_eq!(list_row.status, SessionStatus::Running);

    // Exit the conversation page BEFORE the photo finishes sending.
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close conversation");
    let StoreSnapshot::SessionList(list_after_close) = controller.snapshot(StoreScope::SessionList)
    else {
        panic!("expected session list snapshot");
    };
    let row_after_close = list_after_close
        .rows
        .into_iter()
        .find(|row| row.session_id == "session-idle")
        .expect("session row");
    assert!(
        row_after_close.running,
        "closing conversation while photo upload is in flight must not lose Running status"
    );
    assert_eq!(row_after_close.status, SessionStatus::Running);

    // Reopen the conversation while the photo is STILL uploading.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen conversation");
    let reopened = conversation(&controller);
    assert!(
        reopened.running,
        "reopened conversation must still project running while photo upload is in flight"
    );
    assert!(
        reopened.timeline.iter().any(|item| {
            item.state == ItemState::Pending
                && item.blocks.iter().any(|block| {
                    matches!(
                        &block.payload,
                        crate::app_state::snapshot::BlockPayload::Attachment { name, .. }
                            if name == "Camera-20261231.jpg"
                    )
                })
        }),
        "reopened conversation must preserve the pending photo bubble"
    );

    // Complete the upload and verify receipt settles cleanly.
    backend.send_release.notify_one();
    send_task.await.expect("join").expect("send ok");
    let settled = conversation(&controller);
    assert_eq!(settled.command.status, AppCommandStatus::Settled);
}

#[tokio::test]
async fn photo_send_failed_after_close_persists_retryable_bubble_and_clears_running() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-fail.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");

    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "Camera-fail.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 15,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        })
        .await
        .expect("stage photo");

    let send_task = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SendMessage {
                    text: String::new(),
                    delivery: AppDeliveryChoice::Send,
                })
                .await
        })
    };
    backend.send_entered.notified().await;

    // Exit before the upload fails.
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close conversation");
    backend.send_release.notify_one();
    assert!(send_task.await.expect("join").is_err());

    // Running status clears in session list once the send fails.
    let StoreSnapshot::SessionList(list) = controller.snapshot(StoreScope::SessionList) else {
        panic!("expected session list snapshot");
    };
    let list_row = list
        .rows
        .into_iter()
        .find(|row| row.session_id == "session-idle")
        .expect("session row");
    assert!(!list_row.running);
    assert!(
        list_row.has_failed_send,
        "failed photo send after closing conversation must surface has_failed_send in session list"
    );

    // Reopening the session surfaces the retryable Failed photo bubble intact.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen conversation");
    let reopened = conversation(&controller);
    assert!(
        reopened.timeline.iter().any(|item| {
            item.state == ItemState::Failed
                && item.blocks.iter().any(|block| {
                    matches!(
                        &block.payload,
                        crate::app_state::snapshot::BlockPayload::Attachment { name, .. }
                            if name == "Camera-fail.jpg"
                    )
                })
        }),
        "reopened conversation must keep the failed photo bubble for retry"
    );
    assert!(
        photo.is_file(),
        "staging photo file must remain on disk until the retry succeeds or user discards it"
    );
}

#[tokio::test]
async fn clear_draft_after_close_preserves_staged_photo_attachments() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-draft.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");

    let backend = Arc::new(BarrierBackend::new());
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "Camera-draft.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 15,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        })
        .await
        .expect("stage photo");

    // Simulate a racing ClearDraft arriving after CloseConversation.
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::ClearDraft {
            session: session.clone(),
        })
        .await
        .expect("clear draft");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen");
    controller
        .dispatch(AppAction::LoadDraft {
            session: session.clone(),
        })
        .await
        .expect("load draft");
    let conv = conversation(&controller);
    assert_eq!(
        conv.draft_local_uploads.len(),
        1,
        "ClearDraft after CloseConversation must not wipe persisted photo attachments"
    );
    assert_eq!(conv.draft_local_uploads[0].name, "Camera-draft.jpg");
}

#[tokio::test]
async fn bootstrap_hydrates_persisted_outbox_and_projects_failed_send_badge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-coldstart.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");

    let backend = Arc::new(BarrierBackend::new());
    let session = SessionRef::new("host-local", "session-idle");
    backend
        .send_records
        .lock()
        .expect("send records")
        .insert("0123456789abcdef0123456789abcdef".to_owned());
    backend.saved_outbox.lock().expect("saved outbox").extend([
        crate::app_state::stores::outbox::OutboxEntry {
            client_id: "local-10".to_owned(),
            sequence: 10,
            operation_id: "fedcba9876543210fedcba9876543210".to_owned(),
            session: session.clone(),
            text: String::new(),
            delivery: AppDeliveryChoice::Send,
            attachments: crate::app_state::backend::SendAttachments {
                local_uploads: vec![crate::app_state::snapshot::AppDraftLocalUpload {
                    id: "u-cold".to_owned(),
                    name: "Camera-coldstart.jpg".to_owned(),
                    media_type: "image/jpeg".to_owned(),
                    size_bytes: 15,
                    kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
                    staging_path: photo.to_string_lossy().to_string(),
                    thumbnail_path: None,
                    upload_state: crate::app_state::snapshot::AppDraftUploadState::Staged,
                    error: None,
                }],
                remote_refs: Vec::new(),
            },
            created_at_unix_ms: 1_000,
            state: crate::app_state::stores::outbox::OutboxState::Sending,
            interrupt_after_send: false,
            stop_dispatched: false,
            queued_behind_turn: false,
            accepted_pending_host_sync: false,
            baseline_user_ids: None,
            baseline_complete: false,
        },
        crate::app_state::stores::outbox::OutboxEntry {
            client_id: "local-11".to_owned(),
            sequence: 11,
            operation_id: "0123456789abcdef0123456789abcdef".to_owned(),
            session: session.clone(),
            text: "interrupted on wire".to_owned(),
            delivery: AppDeliveryChoice::Send,
            attachments: crate::app_state::backend::SendAttachments::default(),
            created_at_unix_ms: 1_001,
            state: crate::app_state::stores::outbox::OutboxState::Sending,
            interrupt_after_send: false,
            stop_dispatched: false,
            queued_behind_turn: false,
            accepted_pending_host_sync: false,
            baseline_user_ids: None,
            baseline_complete: false,
        },
    ]);

    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    controller.seed(&scenario);
    controller.shared.update(|_| {});

    let StoreSnapshot::SessionList(list) = controller.snapshot(StoreScope::SessionList) else {
        panic!("expected session list snapshot");
    };
    let row = list
        .rows
        .into_iter()
        .find(|row| row.session_id == "session-idle")
        .expect("session row");
    assert!(
        row.has_failed_send,
        "Bootstrap must project has_failed_send for interrupted persisted outbox entries"
    );

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open conversation");
    let conv = conversation(&controller);
    assert!(
        conv.timeline.iter().any(|item| {
            item.client_id.as_deref() == Some("local-10") && item.state == ItemState::Failed
        }),
        "photo upload interrupted before wire must hydrate as Failed"
    );
    assert!(
        conv.timeline.iter().any(|item| {
            item.client_id.as_deref() == Some("local-11") && item.state == ItemState::Uncertain
        }),
        "send with durable SendRecord must hydrate as Uncertain"
    );

    // Discarding both entries clears has_failed_send on the session list.
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-10".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard failed photo");
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-11".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard uncertain");
    let StoreSnapshot::SessionList(list_after) = controller.snapshot(StoreScope::SessionList)
    else {
        panic!("expected session list snapshot");
    };
    let row_after = list_after
        .rows
        .into_iter()
        .find(|row| row.session_id == "session-idle")
        .expect("session row");
    assert!(
        !row_after.has_failed_send,
        "discarding all failed/uncertain entries must clear has_failed_send"
    );
}

// -- Durable outbox regressions (OUT-1..OUT-6) ------------------------------

/// Authored timestamp used for newly committed messages in the outbox
/// regressions: after the scenario's fixed clock and history rows, so history
/// replacement keeps only the incoming baseline and the newness proof accepts
/// the commit.
const NEW_COMMIT_AUTHORED_MS: i64 = 1_700_000_501_000;

fn barrier_scenario_controller(
    backend: BarrierBackend,
) -> (Arc<AppController>, Arc<BarrierBackend>) {
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    ));
    controller.seed(&scenario);
    (controller, backend)
}

fn spawn_send(
    controller: &Arc<AppController>,
    text: &str,
    delivery: AppDeliveryChoice,
) -> tokio::task::JoinHandle<AppResult<()>> {
    let controller = Arc::clone(controller);
    let text = text.to_owned();
    tokio::spawn(async move {
        controller
            .dispatch(AppAction::SendMessage { text, delivery })
            .await
    })
}

async fn stage_photo(controller: &AppController, path: &std::path::Path, name: &str) {
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: path.to_string_lossy().to_string(),
            name: name.to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 15,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        })
        .await
        .expect("stage photo");
}

fn local_upload(
    path: &std::path::Path,
    name: &str,
) -> crate::app_state::snapshot::AppDraftLocalUpload {
    crate::app_state::snapshot::AppDraftLocalUpload {
        id: format!("u-{name}"),
        name: name.to_owned(),
        media_type: "image/jpeg".to_owned(),
        size_bytes: std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
        kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        staging_path: path.to_string_lossy().to_string(),
        thumbnail_path: None,
        upload_state: crate::app_state::snapshot::AppDraftUploadState::Staged,
        error: None,
    }
}

fn outbox_snapshot(backend: &BarrierBackend) -> Vec<crate::app_state::stores::outbox::OutboxEntry> {
    backend.saved_outbox.lock().expect("saved outbox").clone()
}

fn current_generation(controller: &AppController) -> u64 {
    controller
        .shared
        .state
        .lock()
        .expect("app state")
        .conversation
        .generation()
}

fn outbox_entry(
    client_id: &str,
    sequence: u64,
    session: &SessionRef,
    text: &str,
    delivery: AppDeliveryChoice,
    state: crate::app_state::stores::outbox::OutboxState,
) -> crate::app_state::stores::outbox::OutboxEntry {
    crate::app_state::stores::outbox::OutboxEntry {
        client_id: client_id.to_owned(),
        sequence,
        operation_id: format!("op-{client_id}"),
        session: session.clone(),
        text: text.to_owned(),
        delivery,
        attachments: crate::app_state::backend::SendAttachments::default(),
        created_at_unix_ms: 1_700_000_500_000,
        state,
        interrupt_after_send: false,
        stop_dispatched: false,
        queued_behind_turn: false,
        accepted_pending_host_sync: false,
        baseline_user_ids: None,
        baseline_complete: false,
    }
}

fn session_row(
    controller: &AppController,
    session_id: &str,
) -> crate::app_state::snapshot::SessionRow {
    all(controller)
        .session_list
        .rows
        .into_iter()
        .find(|row| row.session_id == session_id)
        .unwrap_or_else(|| panic!("missing session row {session_id}"))
}

fn live_user_commit_event(
    session: &SessionRef,
    message: crate::conversation::ConversationMessage,
) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::Conversation(ViewUpdate::Message {
            message,
            origin: None,
            preview_prefix: None,
        }),
    }
}

fn commit_live_message(
    controller: &AppController,
    session: &SessionRef,
    generation: u64,
    message: crate::conversation::ConversationMessage,
) {
    controller
        .shared
        .apply_event(generation, live_user_commit_event(session, message));
}

fn state_idle_event(session: &SessionRef) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::Conversation(ViewUpdate::State(
            SessionState::default(),
        )),
    }
}

async fn settle_spawned_cleanup() {
    for _ in 0..64 {
        tokio::task::yield_now().await;
    }
}

fn new_commit_text(message_id: &str, text: &str) -> crate::conversation::ConversationMessage {
    let mut message = committed_user_message(message_id, text);
    message.authored_at_unix_ms = NEW_COMMIT_AUTHORED_MS;
    message
}

fn committed_attachment_message(
    message_id: &str,
    name: &str,
    cache_key: &str,
    authored_at_unix_ms: i64,
) -> crate::conversation::ConversationMessage {
    crate::conversation::ConversationMessage {
        message_id: message_id.into(),
        role: crate::conversation::MessageRole::User,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{message_id}:att"),
            content: Some(crate::conversation::content_block::Content::Attachment(
                crate::conversation::content_block::AttachmentContent {
                    media_type: "image/jpeg".into(),
                    name: name.into(),
                    size: 15,
                    available: true,
                    attachment_ref: format!("att-{message_id}"),
                    cache_key: cache_key.into(),
                    width: 0,
                    height: 0,
                },
            )),
        }],
        authored_at_unix_ms,
        delivery_id: None,
    }
}

fn user_rows(controller: &AppController) -> Vec<crate::app_state::snapshot::TimelineItem> {
    conversation(controller)
        .timeline
        .into_iter()
        .filter(|item| item.role == ItemRole::User)
        .collect()
}

fn offline_idle_page(ids: &[&str]) -> crate::api::SessionList {
    crate::api::SessionList {
        sessions: ids
            .iter()
            .map(|id| {
                let mut summary = cached_summary(id, "/work/idle");
                summary.running = false;
                summary
            })
            .collect(),
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    }
}

// OUT-1: reopen after commit while closed / echo before receipt.

#[tokio::test]
async fn out1_reopen_after_commit_while_closed_shows_single_committed_message() {
    let mut backend = BarrierBackend::new();
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    let send_task = spawn_send(&controller, "hello", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close before acceptance");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "accepted entry retained until echo: {saved:?}"
    );
    assert!(
        matches!(
            saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Accepted {
                message_id: None,
                ..
            }
        ),
        "precondition: HostAccepted without message_id: {:?}",
        saved[0].state
    );
    backend
        .cached_history
        .lock()
        .expect("cached history")
        .replace(vec![new_commit_text("msg-session-1", "hello")]);
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen after commit");
    let rows = user_rows(&controller);
    assert_eq!(
        rows.len(),
        1,
        "one committed user message must render exactly once; observed {:?}",
        rows.iter()
            .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[0].item_id, "msg-session-1");
    assert_eq!(rows[0].state, ItemState::Committed);
    assert!(
        !conversation(&controller)
            .timeline
            .iter()
            .any(|item| item.client_id.is_some() && item.state != ItemState::Committed),
        "no optimistic duplicate may survive history reconciliation: {:?}",
        conversation(&controller).timeline
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the committed history proof must retire the accepted outbox row"
    );
}

#[tokio::test]
async fn out1_online_history_after_commit_heals_hydrated_pending_photo_bubble() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-dup.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");

    let mut backend = BarrierBackend::new();
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    backend.attachment_cache_dir = Some(cache_dir.clone());
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    stage_photo(&controller, &photo, "Camera-dup.jpg").await;
    let send_task = spawn_send(&controller, "", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close before acceptance");
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("accepted photo send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].attachments.local_uploads.len(), 1);
    assert!(
        photo.is_file(),
        "cached-staging photo must survive acceptance for seeding"
    );

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen");
    let reopened = conversation(&controller);
    assert!(
        reopened
            .timeline
            .iter()
            .any(|item| item.client_id.as_deref() == Some("local-1")
                && item.state == ItemState::Pending),
        "precondition: the hydrated accepted entry projects a pending bubble"
    );
    let generation = current_generation(&controller);
    controller.shared.apply_event(
        generation,
        history_snapshot_event(
            &session,
            vec![committed_attachment_message(
                "msg-photo-1",
                "Camera-dup.jpg",
                "ck-photo-1",
                NEW_COMMIT_AUTHORED_MS,
            )],
        ),
    );
    settle_spawned_cleanup().await;
    let rows = user_rows(&controller);
    assert_eq!(
        rows.len(),
        1,
        "online history commit must replace the hydrated pending bubble; observed {:?}",
        rows.iter()
            .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[0].item_id, "msg-photo-1");
    assert_eq!(rows[0].state, ItemState::Committed);
    let local_paths: Vec<&str> = rows[0]
        .blocks
        .iter()
        .filter_map(|block| match &block.payload {
            crate::app_state::snapshot::BlockPayload::Attachment {
                local_path: Some(path),
                ..
            } => Some(path.as_str()),
            _ => None,
        })
        .collect();
    assert!(
        !local_paths
            .iter()
            .any(|path| *path == photo.to_string_lossy()),
        "committed attachment row must not point at the staging file: {local_paths:?}"
    );
    assert!(
        local_paths
            .iter()
            .all(|path| std::path::Path::new(path).starts_with(&cache_dir)),
        "any hydrated local path must be the seeded cache copy: {local_paths:?}"
    );
    assert!(!photo.is_file(), "staging photo is consumed after seeding");
    let cached: Vec<_> = std::fs::read_dir(&cache_dir)
        .expect("cache dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .collect();
    assert_eq!(
        cached.len(),
        1,
        "the retired accepted entry's staged bytes must seed Core's attachment cache"
    );
    assert_eq!(
        std::fs::read(cached[0].path()).expect("seeded bytes"),
        b"fake-jpeg-bytes"
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "retired row must be deleted from the durable outbox"
    );
}

#[tokio::test]
async fn out1_echo_before_receipt_retires_outbox_without_pending_duplicate() {
    let mut backend = BarrierBackend::new();
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    let generation = current_generation(&controller);
    let send_task = spawn_send(&controller, "hello", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    commit_live_message(
        &controller,
        &session,
        generation,
        new_commit_text("msg-session-1", "hello"),
    );
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    settle_spawned_cleanup().await;
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "echo-before-receipt must not leave a stranded Accepted entry: {:?}",
        outbox_snapshot(&backend)
    );
    let conv = conversation(&controller);
    let rows = user_rows(&controller);
    let sent_rows: Vec<_> =
        rows.iter()
            .filter(|item| {
                item.item_id == "msg-session-1"
                || item.client_id.is_some()
                || item.blocks.iter().any(|block| matches!(
                    &block.payload,
                    crate::app_state::snapshot::BlockPayload::Text { text } if text == "hello"
                ))
            })
            .collect();
    assert_eq!(
        sent_rows.len(),
        1,
        "echo before receipt must render one committed user row for the sent message; observed {:?}",
        rows.iter()
            .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(sent_rows[0].item_id, "msg-session-1");
    assert_eq!(sent_rows[0].state, ItemState::Committed);
    assert!(!rows.iter().any(|item| item.client_id.is_some()));
    assert!(
        matches!(
            conv.command.status,
            AppCommandStatus::Accepted | AppCommandStatus::Settled
        ),
        "a live-committed send must not remain Submitted after the receipt; observed {:?}",
        conv.command.status
    );
}

// OUT-2: an authoritative session-list observation resolves the accepted hold.

#[tokio::test]
async fn out2_authoritative_idle_page_clears_accepted_running_hold() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(offline_idle_page(&["session-idle"]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let send_task = spawn_send(&controller, "hi", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    assert!(
        session_row(&controller, "session-idle").running,
        "precondition: accepted hold keeps the row running before an authoritative page"
    );
    for pass in 0..2 {
        controller
            .dispatch(AppAction::LoadSessions {
                host_id: "host-local".into(),
            })
            .await
            .expect("load sessions");
        let row = session_row(&controller, "session-idle");
        assert!(
            !row.running,
            "pass {pass}: an authoritative running=false page must clear the accepted hold; observed running={} status={:?}",
            row.running, row.status
        );
        assert_ne!(
            row.status,
            SessionStatus::Running,
            "pass {pass}: status must follow the authoritative Host projection"
        );
    }
}

#[tokio::test]
async fn out2_load_more_page_clears_accepted_running_hold() {
    let mut first = offline_idle_page(&["session-other"]);
    first.next_cursor = Some("cursor-1".into());
    first.complete = false;
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(first);
    backend.session_more = Some(offline_idle_page(&["session-idle"]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let send_task = spawn_send(&controller, "hi", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    assert!(
        session_row(&controller, "session-idle").running,
        "precondition: accepted hold keeps the row running"
    );
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("load first page");
    controller
        .dispatch(AppAction::LoadMoreSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("load second page");
    let row = session_row(&controller, "session-idle");
    assert!(
        !row.running,
        "a load-more page reporting running=false must clear the accepted hold; observed running={} status={:?}",
        row.running, row.status
    );
    assert_ne!(row.status, SessionStatus::Running);
}

#[tokio::test]
async fn out2_cold_start_hydrated_accepted_entry_follows_authoritative_idle_page() {
    let session = SessionRef::new("host-local", "session-idle");
    let mut entry = outbox_entry(
        "local-7",
        7,
        &session,
        "hi",
        AppDeliveryChoice::Send,
        crate::app_state::stores::outbox::OutboxState::Accepted {
            command_id: Some("cmd-7".into()),
            message_id: Some("msg-7".into()),
        },
    );
    entry.accepted_pending_host_sync = true;
    let mut backend = BarrierBackend::new();
    backend.local_shell = Some(paired_host_shell("host-local"));
    backend.shell_first = Some(paired_host_shell("host-local"));
    backend.sessions = Some(offline_idle_page(&["session-idle"]));
    backend
        .saved_outbox
        .lock()
        .expect("saved outbox")
        .push(entry);
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    wait_until(&controller, |controller| {
        backend
            .session_page_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            > 0
            && all(controller)
                .session_list
                .rows
                .iter()
                .any(|row| row.session_id == "session-idle")
    })
    .await;
    let row = session_row(&controller, "session-idle");
    assert!(
        !row.running,
        "cold start: the first authoritative running=false page must clear the hydrated hold; observed running={} status={:?}",
        row.running, row.status
    );
    assert_ne!(row.status, SessionStatus::Running);
}

// OUT-3: a commit after a transport failure clears the badge and phantom bubble.

fn send_failure_label(failure: SendFailure) -> &'static str {
    match failure {
        SendFailure::Error => "unavailable error",
        SendFailure::Timeout => "timeout",
        SendFailure::Quota => "quota",
        SendFailure::HostRejected => "host rejection",
        SendFailure::AuthenticationRequired => "authentication",
        SendFailure::None => "none",
    }
}

async fn out3_live_commit_after_failure(failure: SendFailure) {
    let mut backend = BarrierBackend::new();
    backend.send_failure = failure;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    let generation = current_generation(&controller);
    let send_task = spawn_send(&controller, "in flight", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    assert!(
        send_task.await.expect("join send").is_err(),
        "precondition: the command lane fails before the commit"
    );
    assert!(
        session_row(&controller, "session-idle").has_failed_send,
        "precondition: the failed entry projects the badge"
    );
    assert!(
        conversation(&controller).timeline.iter().any(|item| {
            item.client_id.is_some()
                && matches!(item.state, ItemState::Failed | ItemState::Uncertain)
        }),
        "precondition: the failed/uncertain optimistic bubble is visible"
    );
    commit_live_message(
        &controller,
        &session,
        generation,
        new_commit_text("msg-session-1", "in flight"),
    );
    settle_spawned_cleanup().await;
    let row = session_row(&controller, "session-idle");
    assert!(
        !row.has_failed_send,
        "a committed echo after a {} failure must clear has_failed_send; saved outbox: {:?}",
        send_failure_label(failure),
        outbox_snapshot(&backend)
    );
    let conv = conversation(&controller);
    assert!(
        matches!(
            conv.command.status,
            AppCommandStatus::Accepted | AppCommandStatus::Settled
        ),
        "the committed proof must not leave the command banner Rejected/Uncertain; observed {:?}",
        conv.command.status
    );
    let rows = user_rows(&controller);
    let sent_rows: Vec<_> = rows
        .iter()
        .filter(|item| {
            item.item_id == "msg-session-1"
                || item.client_id.is_some()
                || item.blocks.iter().any(|block| matches!(
                    &block.payload,
                    crate::app_state::snapshot::BlockPayload::Text { text } if text == "in flight"
                ))
        })
        .collect();
    assert_eq!(
        sent_rows.len(),
        1,
        "the committed echo heals the failed bubble in place; observed {:?}",
        rows.iter()
            .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(sent_rows[0].item_id, "msg-session-1");
    assert_eq!(sent_rows[0].state, ItemState::Committed);
    assert!(
        !rows.iter().any(|item| item.client_id.is_some()),
        "no optimistic failed/uncertain bubble may remain: {rows:?}"
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the committed proof must retire the Failed outbox entry"
    );
}

#[tokio::test]
async fn out3_live_commit_after_unavailable_error_clears_badge_and_heals_command() {
    out3_live_commit_after_failure(SendFailure::Error).await;
}

#[tokio::test]
async fn out3_live_commit_after_timeout_clears_badge_and_heals_command() {
    out3_live_commit_after_failure(SendFailure::Timeout).await;
}

async fn out3_reopen_after_commit(failure: SendFailure) {
    let mut backend = BarrierBackend::new();
    backend.send_failure = failure;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    let send_task = spawn_send(&controller, "in flight", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    assert!(send_task.await.expect("join send").is_err());
    assert!(
        session_row(&controller, "session-idle").has_failed_send,
        "precondition: failure projects the badge"
    );
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close after failure");
    backend
        .cached_history
        .lock()
        .expect("cached history")
        .replace(vec![new_commit_text("msg-session-1", "in flight")]);
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen after commit");
    let row = session_row(&controller, "session-idle");
    assert!(
        !row.has_failed_send,
        "reopening after a {} failure that later committed must not keep the failed badge",
        send_failure_label(failure)
    );
    let rows = user_rows(&controller);
    assert_eq!(
        rows.len(),
        1,
        "reopen must show the committed message once, not plus a phantom Failed/Uncertain bubble; observed {:?}",
        rows.iter()
            .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
            .collect::<Vec<_>>()
    );
    assert_eq!(rows[0].item_id, "msg-session-1");
    assert_eq!(rows[0].state, ItemState::Committed);
    let conv = conversation(&controller);
    assert!(
        !conv
            .timeline
            .iter()
            .any(|item| matches!(item.state, ItemState::Failed | ItemState::Uncertain)),
        "no phantom terminal bubble may survive reopen: {:?}",
        conv.timeline
    );
    assert!(
        matches!(
            conv.command.status,
            AppCommandStatus::Accepted | AppCommandStatus::Settled
        ),
        "reopen must not restore a Rejected/Uncertain banner for a committed send; observed {:?}",
        conv.command.status
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the committed history proof must retire the Failed outbox row: {:?}",
        outbox_snapshot(&backend)
    );
}

#[tokio::test]
async fn out3_reopen_after_commit_heals_failed_bubble_after_unavailable_error() {
    out3_reopen_after_commit(SendFailure::Error).await;
}

#[tokio::test]
async fn out3_reopen_after_commit_heals_failed_bubble_after_timeout() {
    out3_reopen_after_commit(SendFailure::Timeout).await;
}

// OUT-4: accepted entries retire only on proof for that submission; staging
// bytes are seeded before they are released.

#[tokio::test]
async fn out4_old_same_text_history_does_not_retire_new_accepted_entry_or_delete_staging() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-new.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    let old = committed_user_message_at("msg-old", "repeat", 0);
    backend.cached_history = std::sync::Mutex::new(Some(vec![old]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("load baseline history");
    stage_photo(&controller, &photo, "Camera-new.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("accepted repeat send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Accepted {
                message_id: Some(id),
                ..
            } if id == "msg-session-idle"
        ),
        "precondition: accepted with the Host message id: {:?}",
        saved[0].state
    );
    let client_id = saved[0].client_id.clone();
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    // Only the older same-text message is available; the new commit has not
    // been observed yet.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen before the new echo");
    assert!(
        photo.is_file(),
        "an older same-text history message must not delete the new send's staging photo"
    );
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "the accepted entry for the new send must survive an older same-text baseline: {saved:?}"
    );
    assert_eq!(saved[0].client_id, client_id);
    assert!(
        saved[0]
            .attachments
            .local_uploads
            .iter()
            .any(|upload| upload.staging_path == photo.to_string_lossy()),
        "the surviving entry must keep its staging reference for seeding"
    );
    let user = user_rows(&controller);
    assert!(
        user.iter().all(|item| item.item_id != "msg-session-idle"),
        "the new send is not committed yet and must not render as committed: {user:?}"
    );
}

#[tokio::test]
async fn a_failed_send_in_a_long_session_is_not_retired_by_an_older_look_alike() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-long-session.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");

    // A session with more committed user messages than the baseline window
    // keeps. The oldest repeats the text the user is about to send, and none
    // carry a Host timestamp (the adapters that omit it author them at 0).
    let history: Vec<_> = (0..65)
        .map(|index| {
            committed_user_message_at(
                &format!("msg-{index:02}"),
                if index == 0 { "repeat" } else { "older" },
                0,
            )
        })
        .collect();
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.cached_history = std::sync::Mutex::new(Some(history));
    backend.send_failure = SendFailure::HostRejected;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("load baseline history");
    stage_photo(&controller, &photo, "Camera-long-session.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Failed { .. }
        ),
        "precondition: a definitive rejection leaves a retryable failed entry: {:?}",
        saved[0].state
    );
    assert!(
        !saved[0].baseline_complete,
        "precondition: the baseline window could not name the oldest user message"
    );

    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen");

    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "an older look-alike outside the baseline window must not retire a failed send: {saved:?}"
    );
    assert!(
        photo.is_file(),
        "the failed send's staged photo must not be deleted by a look-alike retire"
    );
}

#[tokio::test]
async fn out4_old_attachment_only_history_does_not_retire_new_accepted_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-new.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    let old = committed_attachment_message("msg-old", "Camera-old.jpg", "ck-old", 0);
    backend.cached_history = std::sync::Mutex::new(Some(vec![old]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("load baseline history");
    stage_photo(&controller, &photo, "Camera-new.jpg").await;
    let send_task = spawn_send(&controller, "", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("accepted attachment-only send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert_eq!(saved[0].attachments.local_uploads.len(), 1);
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen before the new echo");
    assert!(
        photo.is_file(),
        "an older attachment message must not delete the new send's staging photo"
    );
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "an older attachment-only history message must not retire the new accepted entry: {saved:?}"
    );
    let user = user_rows(&controller);
    assert!(
        user.iter().any(|item| {
            item.client_id.as_deref() == Some(saved[0].client_id.as_str())
                && item.state == ItemState::Pending
        }),
        "the new in-flight send keeps its own pending bubble while history only has the older message: {user:?}"
    );
    assert!(
        user.iter()
            .any(|item| item.item_id == "msg-old" && item.state == ItemState::Committed),
        "the older committed message stays visible: {user:?}"
    );
}

#[tokio::test]
async fn out4_same_attachment_name_old_history_does_not_retire_new_accepted_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-same.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    let old = committed_attachment_message("msg-old", "Camera-same.jpg", "ck-old", 0);
    backend.cached_history = std::sync::Mutex::new(Some(vec![old]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("load baseline history");
    stage_photo(&controller, &photo, "Camera-same.jpg").await;
    let send_task = spawn_send(&controller, "", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("accepted attachment-only send");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen before the new echo");
    assert!(
        photo.is_file(),
        "the older same-name attachment message must not delete the new staging photo"
    );
    assert_eq!(
        outbox_snapshot(&backend).len(),
        1,
        "the baseline already contained the same-name attachment message; only the new commit may retire the entry: {:?}",
        outbox_snapshot(&backend)
    );
}

#[tokio::test]
async fn out4_single_echo_retires_only_one_of_two_identical_accepted_sends() {
    let mut backend = BarrierBackend::new();
    backend.send_status = crate::api::OnlineStatus::HostAccepted;
    backend.send_message_id = false;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    let generation = current_generation(&controller);
    // First turn-starting Send, then a second identical Steer while the first
    // is still awaiting its committed echo: both are non-Queue accepted sends.
    let first = spawn_send(&controller, "dup", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    first
        .await
        .expect("join first")
        .expect("accepted first duplicate send");
    let second = spawn_send(&controller, "dup", AppDeliveryChoice::Steer);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    second
        .await
        .expect("join second")
        .expect("accepted second duplicate send");
    assert_eq!(
        outbox_snapshot(&backend).len(),
        2,
        "precondition: two identical accepted entries are retained"
    );
    commit_live_message(
        &controller,
        &session,
        generation,
        new_commit_text("msg-dup-1", "dup"),
    );
    settle_spawned_cleanup().await;
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "one committed echo must retire exactly one accepted entry; observed {} remaining for {:?}",
        saved.len(),
        saved
            .iter()
            .map(|entry| entry.client_id.clone())
            .collect::<Vec<_>>()
    );
    let user = user_rows(&controller);
    let committed = user
        .iter()
        .filter(|item| item.state == ItemState::Committed && item.item_id == "msg-dup-1")
        .count();
    let pending = user
        .iter()
        .filter(|item| item.state == ItemState::Pending && item.client_id.is_some())
        .count();
    assert_eq!(
        committed, 1,
        "first echo renders one committed row: {user:?}"
    );
    assert_eq!(
        pending, 1,
        "the second identical send keeps its own pending bubble: {user:?}"
    );
    commit_live_message(
        &controller,
        &session,
        generation,
        new_commit_text("msg-dup-2", "dup"),
    );
    settle_spawned_cleanup().await;
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the second echo retires the remaining entry: {:?}",
        outbox_snapshot(&backend)
    );
    let user = user_rows(&controller);
    assert_eq!(
        user.iter()
            .filter(|item| {
                item.state == ItemState::Committed
                    && (item.item_id.starts_with("msg-dup-") || item.blocks.iter().any(|block| {
                        matches!(
                            &block.payload,
                            crate::app_state::snapshot::BlockPayload::Text { text } if text == "dup"
                        )
                    }))
            })
            .count(),
        2,
        "both sends render as committed: {user:?}"
    );
    assert!(
        !user.iter().any(|item| item.client_id.is_some()),
        "no optimistic bubble survives once both echoes arrived: {user:?}"
    );
}

#[tokio::test]
async fn out4_cached_history_reopen_seeds_staging_photo_before_deleting() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-seed.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir.clone());
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    stage_photo(&controller, &photo, "Camera-seed.jpg").await;
    let send_task = spawn_send(&controller, "", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("accepted photo send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Accepted {
                message_id: Some(id),
                ..
            } if id == "msg-session-idle"
        ),
        "precondition: accepted receipt reports the committed message id: {:?}",
        saved[0].state
    );
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    backend
        .cached_history
        .lock()
        .expect("cached history")
        .replace(vec![committed_attachment_message(
            "msg-session-idle",
            "Camera-seed.jpg",
            "ck-seed-1",
            NEW_COMMIT_AUTHORED_MS,
        )]);
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen with cached committed photo");
    let cached: Vec<_> = std::fs::read_dir(&cache_dir)
        .expect("cache dir")
        .filter_map(Result::ok)
        .filter(|entry| entry.path().is_file())
        .collect();
    assert_eq!(
        cached.len(),
        1,
        "the retired entry's staged photo must seed Core's attachment cache before its staging file is deleted; staging exists={}",
        photo.is_file()
    );
    assert_eq!(
        std::fs::read(cached[0].path()).expect("seeded bytes"),
        b"fake-jpeg-bytes"
    );
    assert!(
        !photo.is_file(),
        "staging photo is removed only after seeding consumed it"
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the committed history baseline retires and deletes the accepted row"
    );
    let user = user_rows(&controller);
    assert_eq!(
        user.iter()
            .filter(|item| item.item_id == "msg-session-idle" && item.state == ItemState::Committed)
            .count(),
        1,
        "the committed photo renders once: {user:?}"
    );
    assert!(
        !user.iter().any(|item| item.client_id.is_some()),
        "no pending duplicate remains: {user:?}"
    );
}

// OUT-5: a deferred stop claimed by the accepted receipt is never replayed.

#[tokio::test]
async fn out5_reopen_before_echo_does_not_replay_a_claimed_deferred_stop() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let send_task = spawn_send(&controller, "task", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer stop");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0,
        "precondition: the stop is deferred while the send is in flight"
    );
    let armed = outbox_snapshot(&backend);
    assert_eq!(armed.len(), 1);
    assert!(armed[0].interrupt_after_send);
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the accepted receipt dispatches the deferred stop once"
    );
    let persisted_armed_after_accept = outbox_snapshot(&backend)
        .first()
        .map(|entry| entry.interrupt_after_send);
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close before echo");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen before echo");
    let generation = current_generation(&controller);
    controller
        .shared
        .apply_event(generation, state_idle_event(&session));
    settle_spawned_cleanup().await;
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "reopen before the echo must not dispatch a second interrupt (persisted armed after acceptance: {persisted_armed_after_accept:?})"
    );
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "the accepted entry is still retained until echo: {saved:?}"
    );
    assert!(
        !saved[0].interrupt_after_send && saved[0].stop_dispatched,
        "the durable entry must record the claimed stop: {:?}",
        saved[0]
    );
}

#[tokio::test]
async fn out5_accepted_after_close_persists_claimed_stop_and_does_not_replay_on_reopen() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let send_task = spawn_send(&controller, "task", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer stop");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close while send in flight");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("accepted send");
    settle_spawned_cleanup().await;
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "closed-at-acceptance dispatches the deferred stop once"
    );
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        !saved[0].interrupt_after_send && saved[0].stop_dispatched,
        "the closed-at-acceptance branch must persist the post-claim entry: {:?}",
        saved[0]
    );
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen before echo");
    let generation = current_generation(&controller);
    controller
        .shared
        .apply_event(generation, state_idle_event(&session));
    settle_spawned_cleanup().await;
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "reopen before echo must not replay the stop that was already dispatched"
    );
}

#[tokio::test]
async fn out5_legacy_persisted_accepted_armed_entry_is_disarmed_on_cold_start() {
    let session = SessionRef::new("host", "session-1");
    let mut entry = outbox_entry(
        "local-7",
        7,
        &session,
        "task",
        AppDeliveryChoice::Send,
        crate::app_state::stores::outbox::OutboxState::Accepted {
            command_id: Some("cmd-7".into()),
            message_id: Some("msg-7".into()),
        },
    );
    entry.interrupt_after_send = true;
    entry.stop_dispatched = false;
    let backend = BarrierBackend::new();
    backend
        .saved_outbox
        .lock()
        .expect("saved outbox")
        .push(entry);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    controller
        .shared
        .apply_event(generation, state_idle_event(&session));
    settle_spawned_cleanup().await;
    let calls = backend
        .interrupt_calls
        .load(std::sync::atomic::Ordering::SeqCst);
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        calls, 0,
        "a legacy Accepted entry already proved by its receipt must never dispatch another stop; saved={saved:?}"
    );
    assert_eq!(saved.len(), 1);
    assert!(
        !saved[0].interrupt_after_send && saved[0].stop_dispatched,
        "hydration must disarm and persist a stale armed Accepted row: {:?}",
        saved[0]
    );
}

// OUT-6: a hydrated queued-behind-turn failure projects a recoverable bubble.

#[tokio::test]
async fn out6_hydrated_queued_behind_turn_failure_projects_bubble_and_discard_clears_badge() {
    let dir = tempfile::tempdir().expect("tempdir");
    let failed_photo = dir.path().join("Camera-failed.jpg");
    let uncertain_photo = dir.path().join("Camera-uncertain.jpg");
    std::fs::write(&failed_photo, b"fake-jpeg-bytes").expect("write failed photo");
    std::fs::write(&uncertain_photo, b"fake-jpeg-bytes").expect("write uncertain photo");
    let session = SessionRef::new("host-local", "session-idle");
    let backend = BarrierBackend::new();
    backend
        .send_records
        .lock()
        .expect("send records")
        .insert("op-local-11".to_owned());
    let mut failed = outbox_entry(
        "local-10",
        10,
        &session,
        "follow up",
        AppDeliveryChoice::Queue,
        crate::app_state::stores::outbox::OutboxState::Sending,
    );
    failed.queued_behind_turn = true;
    failed.attachments = crate::app_state::backend::SendAttachments {
        local_uploads: vec![local_upload(&failed_photo, "Camera-failed.jpg")],
        remote_refs: Vec::new(),
    };
    let mut uncertain = outbox_entry(
        "local-11",
        11,
        &session,
        "",
        AppDeliveryChoice::Queue,
        crate::app_state::stores::outbox::OutboxState::Sending,
    );
    uncertain.queued_behind_turn = true;
    uncertain.attachments = crate::app_state::backend::SendAttachments {
        local_uploads: vec![local_upload(&uncertain_photo, "Camera-uncertain.jpg")],
        remote_refs: Vec::new(),
    };
    backend
        .saved_outbox
        .lock()
        .expect("saved outbox")
        .extend([failed, uncertain]);
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    ));
    controller
        .dispatch(AppAction::Bootstrap)
        .await
        .expect("bootstrap");
    controller.seed(&scenario);
    controller.shared.update(|_| {});
    let row = session_row(&controller, "session-idle");
    assert!(
        row.has_failed_send,
        "precondition: the recovered queue-behind-turn entry projects the failed badge"
    );
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let conv = conversation(&controller);
    let failed_item = conv
        .timeline
        .iter()
        .find(|item| item.client_id.as_deref() == Some("local-10"))
        .unwrap_or_else(|| {
            panic!(
                "a hydrated queued-behind-turn Failed entry must project a retryable bubble; timeline={:?}",
                conv.timeline
                    .iter()
                    .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(failed_item.state, ItemState::Failed);
    assert!(
        failed_item.blocks.iter().any(|block| matches!(
            &block.payload,
            crate::app_state::snapshot::BlockPayload::Attachment { name, .. } if name == "Camera-failed.jpg"
        )),
        "the recovered failed bubble keeps its photo for retry"
    );
    let uncertain_item = conv
        .timeline
        .iter()
        .find(|item| item.client_id.as_deref() == Some("local-11"))
        .unwrap_or_else(|| {
            panic!(
                "a hydrated queued-behind-turn Uncertain entry must project an uncertain bubble; timeline={:?}",
                conv.timeline
                    .iter()
                    .map(|item| (item.item_id.clone(), item.state, item.client_id.clone()))
                    .collect::<Vec<_>>()
            )
        });
    assert_eq!(uncertain_item.state, ItemState::Uncertain);
    assert!(
        failed_photo.is_file() && uncertain_photo.is_file(),
        "staging photos stay until the user discards or retries"
    );
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-10".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard failed queued send");
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-11".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard uncertain queued send");
    assert!(
        !session_row(&controller, "session-idle").has_failed_send,
        "discarding both recovered bubbles must clear the badge"
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "discarding removes both outbox entries: {:?}",
        outbox_snapshot(&backend)
    );
    assert!(
        !failed_photo.is_file() && !uncertain_photo.is_file(),
        "discarding releases the recovered staging photos"
    );
}

fn committed_user_message_at(
    message_id: &str,
    text: &str,
    authored_at_unix_ms: i64,
) -> crate::conversation::ConversationMessage {
    let mut message = committed_user_message(message_id, text);
    message.authored_at_unix_ms = authored_at_unix_ms;
    message
}

// -- Follow-up Core batch: BUG-028 draft-chip staging cleanup -----------------

fn draft_upload_with_thumbnail(
    staging: &std::path::Path,
    thumbnail: &std::path::Path,
    name: &str,
) -> crate::app_state::snapshot::AppDraftLocalUpload {
    let mut upload = local_upload(staging, name);
    upload.id = "upload-chip".to_owned();
    upload.thumbnail_path = Some(thumbnail.to_string_lossy().to_string());
    upload
}

#[tokio::test]
async fn bug028_removing_draft_chip_deletes_staging_and_thumbnail() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("report.bin");
    let thumbnail = dir.path().join("report-thumb.png");
    std::fs::write(&staging, b"private-staged-bytes").expect("write staging");
    std::fs::write(&thumbnail, b"thumb-bytes").expect("write thumbnail");
    let upload = draft_upload_with_thumbnail(&staging, &thumbnail, "report.bin");
    let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
    controller.shared.update(|state| {
        state
            .conversation
            .seed_draft(Some("draft".into()), vec![upload], Vec::new());
    });
    controller
        .dispatch(AppAction::RemoveDraftItem {
            id: "upload-chip".to_owned(),
        })
        .await
        .expect("remove draft chip");
    let conv = conversation(&controller);
    assert!(
        conv.draft_local_uploads.is_empty(),
        "the chip is gone from the snapshot"
    );
    assert!(
        !staging.exists(),
        "removing an explicitly discarded draft chip must delete its staged upload immediately"
    );
    assert!(
        !thumbnail.exists(),
        "removing an explicitly discarded draft chip must delete its staged thumbnail immediately"
    );
}

#[tokio::test]
async fn bug028_removing_draft_chip_keeps_files_still_referenced_by_outbox_until_discard() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("report.bin");
    let thumbnail = dir.path().join("report-thumb.png");
    std::fs::write(&staging, b"private-staged-bytes").expect("write staging");
    std::fs::write(&thumbnail, b"thumb-bytes").expect("write thumbnail");
    let upload = draft_upload_with_thumbnail(&staging, &thumbnail, "report.bin");
    let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
    let session = SessionRef::new("host-local", "session-idle");
    let mut entry = outbox_entry(
        "local-9",
        9,
        &session,
        "resend",
        AppDeliveryChoice::Send,
        crate::app_state::stores::outbox::OutboxState::Failed {
            error: crate::app_state::error::AppError::new(
                crate::app_state::error::ErrorCode::Unavailable,
            ),
        },
    );
    entry.attachments = crate::app_state::backend::SendAttachments {
        local_uploads: vec![upload.clone()],
        remote_refs: Vec::new(),
    };
    controller.shared.mutate(|state| {
        state.outbox.upsert(entry);
        state
            .conversation
            .seed_draft(Some("draft".into()), vec![upload.clone()], Vec::new());
    });
    controller
        .dispatch(AppAction::RemoveDraftItem {
            id: "upload-chip".to_owned(),
        })
        .await
        .expect("remove draft chip");
    assert!(
        staging.is_file() && thumbnail.is_file(),
        "a failed/retry outbox entry still references the same staged bytes, so removing the duplicate draft chip must keep them"
    );
    assert!(conversation(&controller).draft_local_uploads.is_empty());
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-9".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard failed outbox row");
    assert!(
        !staging.exists() && !thumbnail.exists(),
        "discarding the owning outbox row releases the staged bytes it still referenced"
    );
}

#[tokio::test]
async fn bug028_removing_remote_ref_chip_deletes_no_staged_files() {
    let dir = tempfile::tempdir().expect("tempdir");
    let staging = dir.path().join("kept.bin");
    let thumbnail = dir.path().join("kept-thumb.png");
    std::fs::write(&staging, b"private-staged-bytes").expect("write staging");
    std::fs::write(&thumbnail, b"thumb-bytes").expect("write thumbnail");
    let upload = draft_upload_with_thumbnail(&staging, &thumbnail, "kept.bin");
    let remote = crate::app_state::snapshot::AppDraftRemoteRef {
        id: "remote-chip".to_owned(),
        host_name: "Host".to_owned(),
        display_path: "src/main.rs".to_owned(),
        full_path: "/work/src/main.rs".to_owned(),
        kind: crate::app_state::snapshot::AppRemoteEntryKind::File,
    };
    let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
    controller.shared.update(|state| {
        state
            .conversation
            .seed_draft(Some("draft".into()), vec![upload], vec![remote]);
    });
    controller
        .dispatch(AppAction::RemoveDraftItem {
            id: "remote-chip".to_owned(),
        })
        .await
        .expect("remove remote chip");
    let conv = conversation(&controller);
    assert_eq!(conv.draft_local_uploads.len(), 1);
    assert!(conv.draft_remote_refs.is_empty());
    assert!(
        staging.is_file() && thumbnail.is_file(),
        "removing a remote-ref chip must not delete another chip's staged files"
    );
}

// -- Follow-up Core perf batch: PERF-003 / PERF-004 --------------------------

fn perf_text_history(count: usize) -> Vec<crate::conversation::ConversationMessage> {
    (0..count)
        .map(|index| {
            let mut message = committed_user_message(
                &format!("hist-{index}"),
                &format!("history message {index} with a little content"),
            );
            // After every seeded scenario row so history replacement keeps
            // exactly the N requested items (no boundary trim on the first
            // keypress).
            message.authored_at_unix_ms = 1_700_000_010_000 + index as i64;
            message
        })
        .collect()
}

fn seed_perf_history(
    controller: &AppController,
    messages: Vec<crate::conversation::ConversationMessage>,
) {
    controller.shared.mutate(|state| {
        state
            .conversation
            .apply_history_snapshot(&crate::api::HistorySnapshot {
                page: crate::history::HistoryPage {
                    source: crate::history::HistorySource::Online,
                    projection: "perf-history".into(),
                    complete: false,
                    messages,
                    activities: Vec::new(),
                    continuation: None,
                },
                continuity: crate::api::HistoryContinuity::Replacement,
            });
    });
}

fn perf_inventory_list(count: usize) -> crate::api::SessionList {
    let mut sessions = vec![cached_summary("session-idle", "/work/idle")];
    for index in 0..count.saturating_sub(1) {
        sessions.push(cached_summary(&format!("sess-{index:04}"), "/work/idle"));
    }
    crate::api::SessionList {
        sessions,
        source: "remote".into(),
        complete: true,
        next_cursor: None,
        archived_count: 0,
        workspaces: Vec::new(),
    }
}

fn seed_perf_inventory(controller: &AppController, count: usize) {
    let list = perf_inventory_list(count);
    controller.shared.mutate(|state| {
        let token = state.session_list.begin_load("host-local");
        state.session_list.apply_page(
            token,
            "host-local",
            &list,
            &std::collections::HashMap::new(),
            &[],
            false,
        );
    });
}

#[tokio::test]
async fn perf003_composer_cursor_work_is_independent_of_transcript_length() {
    let mut observed = Vec::new();
    for count in [10usize, 1000] {
        let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
        seed_perf_history(&controller, perf_text_history(count));
        {
            let state = controller.shared.state.lock().expect("app state");
            state.conversation.reset_perf_counters();
        }
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: "plain typing without a trigger".into(),
                cursor_utf16: 31,
            })
            .await
            .expect("composer cursor");
        let (snapshots, hydration_visits) = {
            let state = controller.shared.state.lock().expect("app state");
            (
                state.conversation.perf_snapshot_calls(),
                state.conversation.perf_hydration_visits(),
            )
        };
        observed.push((count, snapshots, hydration_visits));
    }
    assert!(
        observed
            .iter()
            .all(|(_, snapshots, visits)| *snapshots <= 1 && *visits == 0),
        "plain composer cursor must build at most the one published snapshot and walk zero transcript items for attachment hydration; observed (N, snapshot_calls, hydration_item_visits) = {observed:?}"
    );
}

#[tokio::test]
async fn perf003_live_commit_builds_only_the_published_conversation_snapshot() {
    let mut observed = Vec::new();
    for count in [10usize, 1000] {
        let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
        seed_perf_history(&controller, perf_text_history(count));
        let session = SessionRef::new("host-local", "session-idle");
        let generation = current_generation(&controller);
        {
            let state = controller.shared.state.lock().expect("app state");
            state.conversation.reset_perf_counters();
        }
        commit_live_message(
            &controller,
            &session,
            generation,
            new_commit_text("msg-perf-live", "perf live commit"),
        );
        let (snapshots, hydration_visits) = {
            let state = controller.shared.state.lock().expect("app state");
            (
                state.conversation.perf_snapshot_calls(),
                state.conversation.perf_hydration_visits(),
            )
        };
        observed.push((count, snapshots, hydration_visits));
    }
    assert!(
        observed.iter().all(|(_, snapshots, _)| *snapshots <= 1),
        "a live committed delta must build at most the one published ConversationSnapshot; observed (N, snapshot_calls, hydration_item_visits) = {observed:?}"
    );
}

#[tokio::test]
async fn perf003_attachment_hydration_is_revision_gated_and_equivalent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir.clone());
    backend.cached_history = std::sync::Mutex::new(Some(vec![committed_attachment_message(
        "msg-attach",
        "Perf.png",
        "ck-perf-1",
        NEW_COMMIT_AUTHORED_MS,
    )]));
    let (controller, _backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open with cached attachment history");
    let attachment_path = |controller: &AppController| -> Option<String> {
        conversation(controller).timeline[0]
            .blocks
            .iter()
            .find_map(|block| match &block.payload {
                crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. } => {
                    local_path.clone()
                }
                _ => None,
            })
    };
    assert_eq!(
        attachment_path(&controller),
        None,
        "before any verified cache copy exists the committed block has no local path"
    );
    // A cache copy landing in the attachment store must hydrate in the same
    // transition and publish the path.
    controller.shared.mutate(|state| {
        state.attachments.remember_cached(
            &session,
            "ck-perf-1",
            crate::app_state::stores::attachments::CachedAttachmentCopy {
                local_path: "/cache/perf-v1.png".into(),
                media_type: "image/png".into(),
                ext: "png".into(),
                bytes: 10,
                sha256: "sha".into(),
            },
        );
    });
    assert_eq!(
        attachment_path(&controller).as_deref(),
        Some("/cache/perf-v1.png"),
        "an attachments-store change hydrates the committed block"
    );
    // Plain typing does not touch the timeline or attachment store: no walk
    // and the hydrated path stays byte-identical.
    controller.shared.mutate(|state| {
        state.conversation.reset_perf_counters();
    });
    controller
        .dispatch(AppAction::UpdateComposerCursor {
            text: "typing while an image is cached".into(),
            cursor_utf16: 30,
        })
        .await
        .expect("cursor");
    let visits = {
        let state = controller.shared.state.lock().expect("app state");
        state.conversation.perf_hydration_visits()
    };
    assert_eq!(
        visits, 0,
        "a keystroke must not walk the transcript when timeline and attachment store are unchanged"
    );
    assert_eq!(
        attachment_path(&controller).as_deref(),
        Some("/cache/perf-v1.png")
    );
    // A replacement cached copy (attachments revision bump) must still update.
    controller.shared.mutate(|state| {
        state.attachments.remember_cached(
            &session,
            "ck-perf-1",
            crate::app_state::stores::attachments::CachedAttachmentCopy {
                local_path: "/cache/perf-v2.png".into(),
                media_type: "image/png".into(),
                ext: "png".into(),
                bytes: 10,
                sha256: "sha".into(),
            },
        );
    });
    assert_eq!(
        attachment_path(&controller).as_deref(),
        Some("/cache/perf-v2.png"),
        "a newer cache copy must be re-hydrated"
    );
    // A new committed message with its own attachment is hydrated on the
    // same transition that inserts it (timeline change).
    let generation = current_generation(&controller);
    commit_live_message(
        &controller,
        &session,
        generation,
        committed_attachment_message(
            "msg-attach-2",
            "Second.png",
            "ck-perf-2",
            NEW_COMMIT_AUTHORED_MS + 1,
        ),
    );
    controller.shared.mutate(|state| {
        state.attachments.remember_cached(
            &session,
            "ck-perf-2",
            crate::app_state::stores::attachments::CachedAttachmentCopy {
                local_path: "/cache/second.png".into(),
                media_type: "image/png".into(),
                ext: "png".into(),
                bytes: 12,
                sha256: "sha2".into(),
            },
        );
    });
    let paths: Vec<Option<String>> = conversation(&controller)
        .timeline
        .iter()
        .filter_map(|item| {
            item.blocks.iter().find_map(|block| match &block.payload {
                crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. } => {
                    Some(local_path.clone())
                }
                _ => None,
            })
        })
        .collect();
    assert_eq!(
        paths,
        vec![
            Some("/cache/perf-v2.png".to_owned()),
            Some("/cache/second.png".to_owned())
        ],
        "timeline replacements retain existing hydrated paths and hydrate new attachment blocks"
    );
}

#[tokio::test]
async fn perf003_composer_cursor_snapshot_equals_direct_projection() {
    let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
    seed_perf_history(&controller, perf_text_history(12));
    controller
        .dispatch(AppAction::UpdateComposerCursor {
            text: "hello @".into(),
            cursor_utf16: 7,
        })
        .await
        .expect("cursor with trigger");
    let published = conversation(&controller);
    let direct = {
        let state = controller.shared.state.lock().expect("app state");
        state.conversation.snapshot()
    };
    assert_eq!(published.revision, direct.revision);
    assert_eq!(published.timeline, direct.timeline);
    assert_eq!(published.preview, direct.preview);
    assert_eq!(published.draft, direct.draft);
    assert_eq!(published.draft_cursor_utf16, direct.draft_cursor_utf16);
    assert_eq!(published.draft_local_uploads, direct.draft_local_uploads);
    assert_eq!(published.draft_remote_refs, direct.draft_remote_refs);
    assert_eq!(published.completion, direct.completion);
    assert_eq!(
        published.connection_presentation,
        direct.connection_presentation
    );
    assert_eq!(published.composer, direct.composer);
    assert_eq!(published.delivery, direct.delivery);
    assert_eq!(published.history, direct.history);
    assert_eq!(published.command, direct.command);
    assert_eq!(published.running, direct.running);
    assert_eq!(published.working, direct.working);
    assert_eq!(published.queue, direct.queue);
    assert_eq!(published.approvals, direct.approvals);
    assert_eq!(published.questions, direct.questions);
    assert_eq!(published.activity, direct.activity);
    assert_eq!(
        published.next_attention_session,
        direct.next_attention_session
    );
}

#[tokio::test]
async fn perf004_keystroke_does_not_scan_unchanged_session_inventory_or_outbox() {
    let mut observed = Vec::new();
    for count in [100usize, 2000] {
        let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
        seed_perf_inventory(&controller, count);
        // Warm the projections (first recompute after the list changed).
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: "a".into(),
                cursor_utf16: 1,
            })
            .await
            .expect("warm-up keypress");
        {
            let mut state = controller.shared.state.lock().expect("app state");
            state.session_list.reset_perf_counters();
        }
        controller
            .dispatch(AppAction::UpdateComposerCursor {
                text: "ab".into(),
                cursor_utf16: 2,
            })
            .await
            .expect("measured keypress");
        let (failed_visits, attention_visits) = {
            let state = controller.shared.state.lock().expect("app state");
            (
                state.session_list.perf_failed_sends_visits(),
                state.session_list.perf_attention_visits(),
            )
        };
        observed.push((count, failed_visits, attention_visits));
    }
    assert!(
        observed
            .iter()
            .all(|(_, failed_visits, attention_visits)| *failed_visits == 0
                && *attention_visits == 0),
        "a plain keystroke with an empty outbox and unchanged session inventory must not scan failed-send rows or next-attention inventory; observed (S, failed_sends_visits, attention_visits) = {observed:?}"
    );
}

#[tokio::test]
async fn perf004_failed_send_badge_and_attention_still_update_when_sources_change() {
    let (controller, _backend) = barrier_scenario_controller(BarrierBackend::new());
    seed_perf_inventory(&controller, 200);
    let session = SessionRef::new("host-local", "session-idle");
    // Warm the cached projections first.
    controller
        .dispatch(AppAction::UpdateComposerCursor {
            text: "a".into(),
            cursor_utf16: 1,
        })
        .await
        .expect("warm-up keypress");
    assert!(!session_row(&controller, "session-idle").has_failed_send);
    let failed_entry = outbox_entry(
        "local-perf",
        1,
        &session,
        "failed",
        AppDeliveryChoice::Send,
        crate::app_state::stores::outbox::OutboxState::Failed {
            error: crate::app_state::error::AppError::new(
                crate::app_state::error::ErrorCode::Unavailable,
            ),
        },
    );
    controller.shared.mutate(|state| {
        state.outbox.upsert(failed_entry);
    });
    assert!(
        session_row(&controller, "session-idle").has_failed_send,
        "a newly failed outbox entry must project its badge in the same transition even after a cached keystroke"
    );
    controller.shared.mutate(|state| {
        state.outbox.remove("local-perf");
    });
    assert!(
        !session_row(&controller, "session-idle").has_failed_send,
        "removing the failed entry clears the cached badge in the same transition"
    );
    // Attention projection follows a row transition even with the display
    // cache warm: another session starts waiting for confirmation.
    controller.shared.mutate(|state| {
        state
            .session_list
            .sync_live_status("host-local", "sess-0001", true, true, None);
    });
    let attention = conversation(&controller)
        .next_attention_session
        .expect("another session needing attention");
    assert_eq!(attention.session.session_id, "sess-0001");
}

// -- Follow-up Core batch: BUG-033 concurrent draft persistence --------------

fn gated_draft_backend(
    gate_call: usize,
) -> (
    BarrierBackend,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.draft_save_entered = Some(Arc::clone(&entered));
    backend.draft_save_release = Some(Arc::clone(&release));
    backend.draft_save_gate_call = Some(gate_call);
    (backend, entered, release)
}

async fn persisted_document(
    backend: &BarrierBackend,
    session: &SessionRef,
) -> Option<crate::app_state::backend::DraftDocument> {
    backend
        .load_draft_document(&session.key())
        .await
        .expect("load persisted draft")
}

#[tokio::test]
async fn bug033_slow_older_save_draft_cannot_overwrite_newer_text() {
    let (backend, entered, release) = gated_draft_backend(0);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let first = {
        let controller = Arc::clone(&controller);
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "a".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "ab".to_owned(),
        })
        .await
        .expect("newer save completes while older is in flight");
    assert_eq!(
        persisted_document(&backend, &session)
            .await
            .map(|document| document.text),
        Some("ab".to_owned()),
        "the newer save is persisted while the older one is gated"
    );
    release.notify_one();
    first
        .await
        .expect("join older save")
        .expect("older save ok");
    assert_eq!(
        persisted_document(&backend, &session)
            .await
            .map(|document| document.text),
        Some("ab".to_owned()),
        "the older gated write must not leave stale text on disk after it completes last"
    );
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("ab"),
        "in-memory projector and persisted draft agree"
    );
}

#[tokio::test]
async fn bug033_in_flight_save_draft_cannot_resurrect_cleared_draft() {
    let (backend, entered, release) = gated_draft_backend(0);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let first = {
        let controller = Arc::clone(&controller);
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "stale".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::ClearDraft {
            session: session.clone(),
        })
        .await
        .expect("clear completes while older save is in flight");
    assert_eq!(persisted_document(&backend, &session).await, None);
    release.notify_one();
    first
        .await
        .expect("join older save")
        .expect("older save ok");
    assert_eq!(
        persisted_document(&backend, &session).await,
        None,
        "an older in-flight save must not resurrect a draft cleared afterwards"
    );
    assert_eq!(
        controller.read_draft(&session).await.expect("read draft"),
        None
    );
    assert!(conversation(&controller).draft.is_none());
}

#[tokio::test]
async fn bug033_overlapping_draft_writes_keep_newest_text_and_attachment_metadata_coherent() {
    let dir = tempfile::tempdir().expect("tempdir");
    let old_photo = dir.path().join("old.bin");
    let new_photo = dir.path().join("new.bin");
    std::fs::write(&old_photo, b"old-bytes").expect("write old");
    std::fs::write(&new_photo, b"new-bytes").expect("write new");
    // Call 0 = staging the old chip, call 1 = the gated SaveDraft("a"),
    // call 2 = staging the new chip, call 3 = SaveDraft("ab").
    let (backend, entered, release) = gated_draft_backend(1);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: old_photo.to_string_lossy().to_string(),
            name: "old.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 9,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage old chip");
    let first = {
        let controller = Arc::clone(&controller);
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "a".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: new_photo.to_string_lossy().to_string(),
            name: "new.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 9,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage new chip while older save is gated");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "ab".to_owned(),
        })
        .await
        .expect("newer save with both chips");
    release.notify_one();
    first
        .await
        .expect("join older save")
        .expect("older save ok");
    let persisted = persisted_document(&backend, &session)
        .await
        .expect("persisted draft document");
    let names: Vec<&str> = persisted
        .local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        persisted.text, "ab",
        "the newest text must survive an older overlapping write"
    );
    assert_eq!(
        names,
        vec!["old.bin", "new.bin"],
        "persisted text and attachment metadata must come from the same newest document"
    );
    // Reopening/loading restores text and both chips together.
    controller
        .dispatch(AppAction::LoadDraft {
            session: session.clone(),
        })
        .await
        .expect("load persisted draft");
    let conv = conversation(&controller);
    assert_eq!(conv.draft.as_deref(), Some("ab"));
    let restored: Vec<&str> = conv
        .draft_local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(restored, vec!["old.bin", "new.bin"]);
}

#[tokio::test]
async fn bug033_clear_draft_with_attachment_clears_text_without_losing_chip_or_resurrecting_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("keep.bin");
    std::fs::write(&photo, b"keep-bytes").expect("write");
    // Call 0 = staging chip, call 1 = gated SaveDraft("a"), call 2 = clear-with-attachments persist.
    let (backend, entered, release) = gated_draft_backend(1);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "keep.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 10,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage chip");
    let first = {
        let controller = Arc::clone(&controller);
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "a".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::ClearDraft {
            session: session.clone(),
        })
        .await
        .expect("clear text while keeping attachment");
    release.notify_one();
    first
        .await
        .expect("join older save")
        .expect("older save ok");
    let persisted = persisted_document(&backend, &session)
        .await
        .expect("cleared-text document keeps attachment metadata");
    assert_eq!(
        persisted.text, "",
        "older in-flight text must not be resurrected over the newer clear"
    );
    let names: Vec<&str> = persisted
        .local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        names,
        vec!["keep.bin"],
        "clearing the draft text preserves the staged chip in the same document"
    );
}

#[tokio::test]
async fn bug033_r1_failed_send_restore_cannot_overwrite_newer_saved_draft() {
    let dir = tempfile::tempdir().expect("tempdir");
    let old_photo = dir.path().join("old-failed-send.bin");
    std::fs::write(&old_photo, b"old-attachment").expect("write old");
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.draft_doc_load_entered = Some(Arc::clone(&entered));
    backend.draft_doc_load_release = Some(Arc::clone(&release));
    backend.draft_doc_load_gate_once = true;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    // The failed send's conditional draft restore starts first and reads the
    // empty disk left by the send-clear.
    let attachments = crate::app_state::backend::SendAttachments {
        local_uploads: vec![local_upload(&old_photo, "old-failed-send.bin")],
        remote_refs: Vec::new(),
    };
    let restore = {
        let controller = Arc::clone(&controller);
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .restore_persisted_draft_document(&session, "old", &attachments, false)
                .await;
        })
    };
    entered.notified().await;
    // The user has reopened the session and typed a newer non-empty draft
    // while the restore's disk read is still in flight.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "new".to_owned(),
        })
        .await
        .expect("newer save completes while restore read is gated");
    assert_eq!(
        persisted_document(&backend, &session)
            .await
            .map(|document| document.text),
        Some("new".to_owned()),
        "newer SaveDraft is on disk before the stale restore resumes"
    );
    release.notify_one();
    restore.await.expect("join restore");
    let persisted = persisted_document(&backend, &session)
        .await
        .expect("newer draft remains persisted");
    assert_eq!(
        persisted.text, "new",
        "an older failed-send restore must not overwrite a newer non-empty SaveDraft"
    );
    assert!(
        persisted.local_uploads.is_empty(),
        "the failed send's old attachment metadata must not be resurrected over the newer draft"
    );
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("new"),
        "in-memory composer and disk keep the newer draft"
    );
}

#[tokio::test]
async fn bug033_r1_unconditional_restore_does_not_drop_newer_staged_chip() {
    let dir = tempfile::tempdir().expect("tempdir");
    let old_photo = dir.path().join("old-failed-send.bin");
    let new_photo = dir.path().join("new-chip.bin");
    std::fs::write(&old_photo, b"old-attachment").expect("write old");
    std::fs::write(&new_photo, b"new-chip").expect("write new");
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    // The user reopened and staged a fresh chip while the failed send was in
    // flight; staging records a newer Document(new-chip) intent on disk.
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: new_photo.to_string_lossy().to_string(),
            name: "new-chip.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 8,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage newer chip");
    let old_attachments = crate::app_state::backend::SendAttachments {
        local_uploads: vec![local_upload(&old_photo, "old-failed-send.bin")],
        remote_refs: Vec::new(),
    };
    // The in-flight failure path restores unconditionally; it must not erase
    // the newer staged chip with the failed send's older captured attachments.
    controller
        .restore_persisted_draft_document(&session, "old", &old_attachments, true)
        .await;
    let persisted = persisted_document(&backend, &session)
        .await
        .expect("newer staged draft remains persisted");
    let names: Vec<&str> = persisted
        .local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        persisted.text, "",
        "an unconditional older restore must not overwrite the newer text intent"
    );
    assert_eq!(
        names,
        vec!["new-chip.bin"],
        "an unconditional older restore must not drop a newer staged chip"
    );
}

// -- Pass 3 Core-Cloud: BUG-041 revoke/held-retry failure ---------------------

async fn bug041_quota_blocked_connect_controller(
    cloud_connect_revoked: bool,
) -> (Arc<BarrierBackend>, AppController, SessionRef) {
    let mut backend = BarrierBackend::new();
    backend.service = crate::api::ClientService::WhaleReinCloud;
    backend.cloud_account =
        std::sync::Mutex::new(Some(crate::app_state::scenario::scenario_cloud_account()));
    backend.cloud_directory = Some(vec![cloud_directory_host("host-1", "absent", true)]);
    backend.cloud_connect = Some(crate::app_state::snapshot::CloudConnectOutcome {
        operation_id: None,
        host_id: "host-1".to_owned(),
        device_id: "device-1".to_owned(),
        fingerprint: "ab".repeat(32),
    });
    backend.cloud_connect_revoked = cloud_connect_revoked;
    *backend.cloud_device_rows.lock().expect("devices") = vec![
        crate::app_state::snapshot::CloudClientDeviceInfo {
            client_id: "device-old".to_owned(),
            device_name: "Old iPhone".to_owned(),
            platform: "ios".to_owned(),
            state: "active".to_owned(),
            created_at: String::new(),
            last_seen_at: String::new(),
            is_current: false,
            state_kind: crate::app_state::CloudClientDeviceState::Active,
        },
        crate::app_state::snapshot::CloudClientDeviceInfo {
            client_id: "device-new".to_owned(),
            device_name: "This iPhone".to_owned(),
            platform: "ios".to_owned(),
            state: "active".to_owned(),
            created_at: String::new(),
            last_seen_at: String::new(),
            is_current: true,
            state_kind: crate::app_state::CloudClientDeviceState::Active,
        },
    ];
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::CloudDirectory)
        .await
        .expect("directory");
    *backend.cloud_failure.lock().expect("cloud failure") =
        Some(crate::api::CoreError::DeviceQuotaExceeded);
    let error = controller
        .dispatch(AppAction::ConnectCloud {
            host_id: "host-1".to_owned(),
        })
        .await
        .expect_err("workspace device quota");
    assert_eq!(error.code, ErrorCode::DeviceQuotaExceeded);
    let cloud = shell(&controller).cloud;
    assert_eq!(
        cloud.removal_retry,
        Some(crate::app_state::CloudDeviceRemovalRetry {
            host_id: "host-1".to_owned(),
            state: crate::app_state::CloudDeviceRemovalRetryState::Waiting,
        })
    );
    let session = SessionRef::new("host-1", "session-1");
    (backend, controller, session)
}

#[tokio::test]
async fn bug041_revoked_retry_failure_still_refreshes_devices_and_is_scoped_to_connect() {
    let (calls, controller, _session) = bug041_quota_blocked_connect_controller(true).await;
    let result = controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-old".to_owned(),
        })
        .await;
    assert_eq!(
        calls
            .cloud_devices_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a confirmed removal must refresh the fenced device list even when the retry connect fails"
    );
    let retry_error = result.expect_err("retry failure is surfaced as the typed connect error");
    assert_eq!(retry_error.code, ErrorCode::Revoked);
    let cloud = shell(&controller).cloud;
    assert!(
        cloud
            .devices
            .iter()
            .all(|device| device.client_id != "device-old"),
        "the removed device must not remain in the cached device list: {:?}",
        cloud.devices
    );
    assert_eq!(
        cloud.active_device_count, 1,
        "active device count must be recomputed from the refreshed list"
    );
    assert!(
        cloud.removal_retry.is_none(),
        "a non-quota retry failure consumes the held retry, as direct ConnectCloud does"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::CloudErrorScope::Connect),
        "the retry failure stays surfaced as a connect-scoped error, not a removal failure"
    );
    assert_eq!(
        cloud.error.as_ref().map(|error| error.code),
        Some(ErrorCode::Revoked)
    );
    assert_eq!(
        cloud.account.as_ref().map(|a| a.account_id.as_str()),
        Some("account-scenario")
    );
    assert_eq!(
        calls
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "Core retries exactly once after the confirmed removal"
    );
}

#[tokio::test]
async fn bug041_quota_again_retry_failure_refreshes_devices_and_keeps_retry_waiting() {
    let (calls, controller, _session) = bug041_quota_blocked_connect_controller(false).await;
    *calls.cloud_connect_error.lock().expect("connect error") =
        Some(crate::api::CoreError::DeviceQuotaExceeded);
    let result = controller
        .dispatch(AppAction::CloudRevokeDevice {
            client_id: "device-old".to_owned(),
        })
        .await;
    assert_eq!(
        calls
            .cloud_devices_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "quota-again retry failure must still refresh the fenced device list"
    );
    let retry_error = result.expect_err("quota-again retry failure is surfaced as the typed error");
    assert_eq!(retry_error.code, ErrorCode::DeviceQuotaExceeded);
    let cloud = shell(&controller).cloud;
    assert!(
        cloud
            .devices
            .iter()
            .all(|device| device.client_id != "device-old"),
        "the removed device must be removed from the cached list: {:?}",
        cloud.devices
    );
    assert_eq!(cloud.active_device_count, 1);
    assert_eq!(
        cloud.removal_retry,
        Some(crate::app_state::CloudDeviceRemovalRetry {
            host_id: "host-1".to_owned(),
            state: crate::app_state::CloudDeviceRemovalRetryState::Waiting,
        }),
        "hitting the quota again leaves the held retry waiting for another confirmed removal"
    );
    assert_eq!(
        cloud.error_scope,
        Some(crate::app_state::CloudErrorScope::Connect),
        "the quota-again retry failure is surfaced under the connect scope"
    );
    assert_eq!(
        cloud.error.as_ref().map(|error| error.code),
        Some(ErrorCode::DeviceQuotaExceeded)
    );
    assert!(cloud.last_connect.is_none());
    assert_eq!(
        calls
            .cloud_connect_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

// -- Pass 3 Core-Cloud: BUG-039 cold-restart recovery -------------------------

#[tokio::test]
async fn bug039_fresh_controller_recovers_durable_pending_attempt_before_starting_new_one() {
    use std::sync::atomic::Ordering;

    let backend = Arc::new(cloud_auth_recovery_backend());
    *backend.cloud_complete_error.lock().expect("complete") =
        Some(|| crate::api::CoreError::Timeout);
    *backend.cloud_recover_error.lock().expect("recover") = Some(|| crate::api::CoreError::Timeout);
    let first_process = AppController::new(backend.clone());
    first_process
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("initial start");
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 1);
    let error = first_process
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=c&state=s".to_owned(),
        })
        .await
        .expect_err("lost exchange response and immediate recovery timeout");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 1);
    assert!(
        shell(&first_process).cloud.auth_attempt.is_some(),
        "original process keeps its in-memory attempt"
    );
    assert!(
        backend
            .cloud_auth_pending
            .load(std::sync::atomic::Ordering::SeqCst),
        "the native attempt remains durable in Core after uncertain exchange/recovery"
    );
    drop(first_process);

    // App relaunch: fresh controller over the same durable Core/backend. Its
    // shell starts with no in-memory auth_attempt.
    *backend.cloud_recover_error.lock().expect("recover") = None;
    let relaunched = AppController::new(backend.clone());
    assert!(
        shell(&relaunched).cloud.auth_attempt.is_none(),
        "cold shell has no in-memory attempt projection"
    );
    relaunched
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("retry start recovers the durable attempt");
    assert_eq!(
        backend.cloud_start_calls.load(Ordering::SeqCst),
        1,
        "a cold restart must recover the pending attempt instead of starting a second attempt"
    );
    assert_eq!(
        backend.cloud_recover_calls.load(Ordering::SeqCst),
        2,
        "recovery ran once in the first process and once after restart"
    );
    let cloud = shell(&relaunched).cloud;
    assert!(cloud.auth_attempt.is_none());
    assert_eq!(cloud.phase, crate::app_state::CloudPhase::SignedIn);
    assert!(cloud.account.is_some());
    assert!(
        !backend
            .cloud_auth_pending
            .load(std::sync::atomic::Ordering::SeqCst),
        "successful recovery consumes the pending attempt"
    );
}

#[tokio::test]
async fn bug039_dead_recover_rejection_clears_projected_attempt_and_next_start_is_fresh() {
    use std::sync::atomic::Ordering;

    let backend = Arc::new(cloud_auth_recovery_backend());
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("start");
    assert!(shell(&controller).cloud.auth_attempt.is_some());
    assert!(backend
        .cloud_auth_pending
        .load(std::sync::atomic::Ordering::SeqCst));

    // Core's /me answers 401/403: the attempt is consumed/definitively dead,
    // retired durably, and the projection must not keep offering a credential
    // Core no longer has.
    *backend.cloud_recover_error.lock().expect("recover") =
        Some(|| crate::api::CoreError::Unauthorized);
    let error = controller
        .dispatch(AppAction::CloudAuthRecover)
        .await
        .expect_err("consumed attempt");
    assert_eq!(error.code, ErrorCode::Unauthorized);
    assert!(
        !backend
            .cloud_auth_pending
            .load(std::sync::atomic::Ordering::SeqCst),
        "definitive rejection retires the durable attempt"
    );
    assert!(
        shell(&controller).cloud.auth_attempt.is_none(),
        "dead attempt must not remain projected after Core retired it"
    );

    // A later start does not attempt recovery again; it starts fresh.
    *backend.cloud_recover_error.lock().expect("recover") = None;
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("fresh start after dead attempt retired");
    assert_eq!(backend.cloud_recover_calls.load(Ordering::SeqCst), 1);
    assert_eq!(backend.cloud_start_calls.load(Ordering::SeqCst), 2);
    assert!(shell(&controller).cloud.auth_attempt.is_some());
}

#[tokio::test]
async fn bug039_uncertain_recover_failure_keeps_projected_and_durable_attempt() {
    let backend = Arc::new(cloud_auth_recovery_backend());
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("start");
    *backend.cloud_recover_error.lock().expect("recover") = Some(|| crate::api::CoreError::Timeout);
    let error = controller
        .dispatch(AppAction::CloudAuthRecover)
        .await
        .expect_err("inconclusive recovery");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert!(shell(&controller).cloud.auth_attempt.is_some());
    assert!(backend
        .cloud_auth_pending
        .load(std::sync::atomic::Ordering::SeqCst));
    // Retrying start still recovers instead of replacing.
    *backend.cloud_recover_error.lock().expect("recover") = None;
    controller
        .dispatch(AppAction::CloudAuthStartFromInstance)
        .await
        .expect("recover on retry");
    assert_eq!(
        backend
            .cloud_start_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    assert_eq!(
        backend
            .cloud_recover_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
    assert_eq!(
        shell(&controller).cloud.phase,
        crate::app_state::CloudPhase::SignedIn
    );
}

// -- Pass 4 Core pairing/attachments: BUG-060 retry after eviction ------------

#[tokio::test]
async fn bug060_manual_retry_after_cached_copy_loss_starts_a_new_download() {
    use std::sync::atomic::Ordering;
    let dir = std::env::temp_dir().join(format!("whalerein-bug060-{}", crate::util::random_id(8)));
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(paired_host_shell("host"));
    backend.attachment_cache_dir = Some(dir.clone());
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    let session = SessionRef::new("host", "session-a");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("shell");

    // Earlier download completed and verified; then its cache copy was
    // evicted/OS-purged, leaving only the Completed transfer row in memory.
    controller.shared.mutate_mut(|state| {
        let generation = state
            .attachments
            .begin_cached_download(
                &session,
                "stable-key",
                "ref-old",
                "demo.png",
                "image/png",
                crate::app_state::snapshot::TransferOrigin::Auto,
            )
            .expect("initial generation");
        assert!(state.attachments.complete(
            &session,
            "stable-key",
            generation,
            &crate::api::DownloadOutcome {
                path: std::path::PathBuf::from("/cache/gone/demo.png"),
                name: "demo.png".into(),
                bytes: 12,
                sha256: "deadbeef".into(),
                media_type: "image/png".into(),
                verified: true,
            },
        ));
    });

    controller
        .dispatch(AppAction::EnsureAttachmentCached {
            session: session.clone(),
            cache_key: "stable-key".to_owned(),
            attachment_ref: "ref-new".to_owned(),
            media_type: "image/png".to_owned(),
            name: "demo.png".to_owned(),
            size: 12,
            network_tier: crate::app_state::action::NetworkTier::Unconstrained,
            manual: true,
        })
        .await
        .expect("manual retry accepted");
    wait_until(&controller, |_| {
        backend.download_calls.load(Ordering::SeqCst) == 1
    })
    .await;
    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        1,
        "a manual retry after eviction must issue a fresh Host download"
    );
    let attachments = all(&controller).attachments;
    let transfer = attachments
        .transfers
        .iter()
        .find(|transfer| transfer.cache_key == "stable-key")
        .expect("transfer");
    assert_ne!(
        transfer.state,
        TransferState::Completed,
        "the stale Completed transfer must be replaced by the new generation, not left as a failed no-op"
    );
    assert_eq!(transfer.attachment_ref, "ref-new");
    drop(controller);
    let _ = std::fs::remove_dir_all(dir);
}

// -- Pass 4 Core pairing/attachments: BUG-061 seed/sync -----------------------

fn bug061_upload(
    path: &std::path::Path,
    id: &str,
    name: &str,
) -> crate::app_state::snapshot::AppDraftLocalUpload {
    crate::app_state::snapshot::AppDraftLocalUpload {
        id: id.to_owned(),
        name: name.to_owned(),
        media_type: "image/png".to_owned(),
        size_bytes: std::fs::metadata(path).map(|meta| meta.len()).unwrap_or(0),
        kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        staging_path: path.to_string_lossy().to_string(),
        thumbnail_path: None,
        upload_state: crate::app_state::snapshot::AppDraftUploadState::Staged,
        error: None,
    }
}

#[tokio::test]
async fn bug061_seeding_sent_uploads_evicting_cached_copy_clears_stale_hydration() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let old_path = cache_dir.join("ck-old.jpg");
    std::fs::write(&old_path, b"old-cache-file").expect("old cache file");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir.clone());
    backend.attachment_cache_budget = Some(100);
    backend.cached_history = std::sync::Mutex::new(Some(vec![committed_attachment_message(
        "msg-old-cached",
        "Old.png",
        "ck-old",
        NEW_COMMIT_AUTHORED_MS,
    )]));
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    // Preload the old cached row near the scripted budget (bytes metadata > real
    // placeholder length, like a large verified photo in the LRU index).
    controller
        .shared
        .backend
        .record_cached_attachment(&crate::app_state::backend::CachedAttachment {
            session: session.key(),
            cache_key: "ck-old".to_owned(),
            media_type: "image/jpeg".to_owned(),
            ext: "jpg".to_owned(),
            bytes: 90,
            sha256: "old-sha".to_owned(),
            local_path: old_path.to_string_lossy().to_string(),
            last_accessed_unix_ms: 1,
        })
        .expect("record old cached attachment");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open cached history");
    controller.shared.mutate(|state| {
        state.attachments.remember_cached(
            &session,
            "ck-old",
            crate::app_state::stores::attachments::CachedAttachmentCopy {
                local_path: old_path.to_string_lossy().to_string(),
                media_type: "image/jpeg".to_owned(),
                ext: "jpg".to_owned(),
                bytes: 90,
                sha256: "old-sha".to_owned(),
            },
        );
    });
    let old_local_path = |controller: &AppController| -> Option<String> {
        conversation(controller).timeline[0]
            .blocks
            .iter()
            .find_map(|block| match &block.payload {
                crate::app_state::snapshot::BlockPayload::Attachment { local_path, .. } => {
                    local_path.clone()
                }
                _ => None,
            })
    };
    assert_eq!(
        old_local_path(&controller).as_deref(),
        Some(old_path.to_string_lossy().as_ref()),
        "old block is hydrated to the verified cached copy before the send"
    );
    assert!(old_path.is_file());

    // A newly staged 64-byte photo is sent and seeded into the cache; 90 + 64
    // exceeds the scripted 100-byte budget, so the LRU evicts and deletes the
    // old cached file while the old completed block/transfer survives.
    let staging = dir.path().join("new-upload.png");
    std::fs::write(&staging, vec![7u8; 64]).expect("staging bytes");
    controller.shared.seed_sent_uploads_into_attachment_cache(
        &session,
        vec![(
            bug061_upload(&staging, "u-new", "New.png"),
            "ck-new".to_owned(),
            "att-new".to_owned(),
            "image/png".to_owned(),
        )],
    );
    assert!(
        !old_path.exists(),
        "the LRU eviction deletes the old cached file"
    );
    let live = backend.cached_attachments().expect("cached rows");
    assert!(
        live.iter().all(|row| row.cache_key != "ck-old"),
        "old row was evicted from the persistent index: {live:?}"
    );
    assert!(live.iter().any(|row| row.cache_key == "ck-new"));
    let state = controller.shared.state.lock().expect("app state");
    assert!(
        state.attachments.cached_copy(&session, "ck-old").is_none(),
        "evicted copy must be dropped from the in-memory verified index"
    );
    let new_copy = state
        .attachments
        .cached_copy(&session, "ck-new")
        .expect("new seeded copy stays cached");
    assert!(std::path::Path::new(&new_copy.local_path).is_file());
    drop(state);
    assert!(
        old_local_path(&controller)
            .as_deref()
            .is_none_or(|path| std::path::Path::new(path).is_file()),
        "visible block must not keep a local_path to the file the seed evicted"
    );
}

#[tokio::test]
async fn bug061_seed_batch_over_budget_remembers_only_live_keys() {
    let dir = tempfile::tempdir().expect("tempdir");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir.clone());
    backend.attachment_cache_budget = Some(100);
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let first = dir.path().join("first.png");
    let second = dir.path().join("second.png");
    std::fs::write(&first, vec![1u8; 60]).expect("first bytes");
    std::fs::write(&second, vec![2u8; 60]).expect("second bytes");
    controller.shared.seed_sent_uploads_into_attachment_cache(
        &session,
        vec![
            (
                bug061_upload(&first, "u-first", "First.png"),
                "ck-first".to_owned(),
                "att-first".to_owned(),
                "image/png".to_owned(),
            ),
            (
                bug061_upload(&second, "u-second", "Second.png"),
                "ck-second".to_owned(),
                "att-second".to_owned(),
                "image/png".to_owned(),
            ),
        ],
    );
    let live: Vec<String> = backend
        .cached_attachments()
        .expect("cached rows")
        .into_iter()
        .map(|row| row.cache_key)
        .collect();
    assert_eq!(
        live,
        vec!["ck-second".to_owned()],
        "the second seed's commit evicts the earlier seed over budget"
    );
    let state = controller.shared.state.lock().expect("app state");
    assert!(
        state
            .attachments
            .cached_copy(&session, "ck-first")
            .is_none(),
        "an evicted seed from the same batch must not be remembered as cached"
    );
    let second_copy = state
        .attachments
        .cached_copy(&session, "ck-second")
        .expect("the surviving seed is remembered");
    assert!(
        std::path::Path::new(&second_copy.local_path).is_file(),
        "surviving seed file exists"
    );
}

// -- Pass 4 Core pairing/attachments: BUG-063 cancel after approval -----------

#[tokio::test(start_paused = true)]
async fn bug063_cancel_after_approval_does_not_abort_committed_pairing_or_report_cancelled() {
    let commit_delay = 5_000;
    let controller = scenario_controller_with_behavior(
        "conversation.idle-ready",
        crate::app_state::scenario::ScenarioBehavior {
            pairing_commit_delay_ms: commit_delay,
            ..Default::default()
        },
    );
    controller
        .dispatch(AppAction::PairingStart {
            invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
        })
        .await
        .expect("start");
    wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: None,
        })
        .await
        .expect("approve");
    // Let the backend consume the approval and enter its commit window.
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    let error = controller
        .dispatch(AppAction::PairingCancel)
        .await
        .expect_err("cancel after approval was taken must be refused while pairing commits");
    assert_eq!(
        error.code,
        ErrorCode::Conflict,
        "cancelling a committing pairing reports a conflict, not a successful cancel"
    );
    let pending = pairing(&controller);
    assert!(
        pending.outcome.is_none(),
        "a refused cancel must not publish a terminal cancelled outcome: {:?}",
        pending.outcome
    );
    assert!(
        pending.prompt.is_some(),
        "the approved prompt stays projected until the commit settles"
    );

    // The in-flight commit is not aborted: it completes normally and reports
    // the paired Host rather than Cancelled.
    tokio::time::advance(Duration::from_millis(commit_delay + 1)).await;
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
    let outcome = pairing.outcome.expect("outcome");
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    assert_eq!(
        outcome.host_id.as_deref(),
        Some(scenario.host_id.as_str()),
        "the approved pairing commit must publish its real Host outcome"
    );
    assert!(outcome.code.is_none());
    assert!(outcome.failure.is_none());
}

// -- Pass 5 Core history/stop/command: BUG-072/073 ----------------------------

async fn bug072_in_flight_send_controller() -> (
    Arc<BarrierBackend>,
    Arc<AppController>,
    SessionRef,
    SessionRef,
    tokio::task::JoinHandle<AppResult<()>>,
) {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "slow pending task".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    (backend, controller, session_a, session_b, send_task)
}

fn has_pending_bubble(controller: &AppController) -> bool {
    conversation(controller).timeline.iter().any(|item| {
        item.role == ItemRole::User && item.state == ItemState::Pending && item.client_id.is_some()
    })
}

#[tokio::test]
async fn bug072_switch_back_without_stop_still_hydrates_pending_bubble_and_running() {
    let (backend, controller, session_a, session_b, send_task) =
        bug072_in_flight_send_controller().await;
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened = conversation(&controller);
    assert!(
        has_pending_bubble(&controller),
        "switching back without a stop must hydrate the pending optimistic bubble: {:?}",
        reopened.timeline
    );
    assert!(
        reopened.running,
        "pending optimistic send keeps the conversation running"
    );
    assert_eq!(reopened.command.status, AppCommandStatus::Submitted);
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
}

#[tokio::test]
async fn bug072_switch_back_with_armed_stop_keeps_pending_bubble_running_and_single_interrupt() {
    let (backend, controller, session_a, session_b, send_task) =
        bug072_in_flight_send_controller().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer stop");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    let reopened = conversation(&controller);
    assert!(
        has_pending_bubble(&controller),
        "a carried stop must not suppress hydration of its in-flight send bubble: {:?}",
        reopened.timeline
    );
    assert!(
        reopened.running,
        "the carried in-flight send must keep the reopened conversation running"
    );
    assert_eq!(
        reopened.command.status,
        AppCommandStatus::Submitted,
        "the reopened conversation must show the pending submission banner"
    );

    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
    for _ in 0..50 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the carried stop still dispatches exactly once when the accepted receipt lands"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );
}

#[tokio::test]
async fn bug073_accepted_receipt_after_carried_live_commit_proof_dispatches_one_interrupt() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let a_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();
    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    commit_user_message(&controller, &session_a, a_generation, "in flight");
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        0
    );
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    for _ in 0..100 {
        if backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "reopening after a non-current live-commit proof dispatches one interrupt"
    );
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "the later accepted send receipt must not claim and dispatch the carried stop a second time"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .clone(),
        vec!["session-a"]
    );
}

#[tokio::test]
async fn bug073_carried_proof_disarmed_even_when_reopened_again_before_accepted_receipt() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open a");
    let a_generation = controller
        .shared
        .state
        .lock()
        .expect("state")
        .conversation
        .generation();
    let send_controller = Arc::clone(&controller);
    let send_task = tokio::spawn(async move {
        send_controller
            .dispatch(AppAction::SendMessage {
                text: "in flight".into(),
                delivery: AppDeliveryChoice::Send,
            })
            .await
    });
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b");
    commit_user_message(&controller, &session_a, a_generation, "in flight");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen a");
    for _ in 0..100 {
        if backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1
    );
    // Switch away again before the accepted send receipt lands; the receipt
    // now takes the closed/other-conversation branch.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("open b again");
    backend.send_release.notify_one();
    send_task.await.expect("join send").expect("send ok");
    for _ in 0..100 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .interrupt_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a disarmed carried stop must not be reclaimed from the closed branch"
    );
}

#[tokio::test]
async fn retrying_a_cancelled_cached_download_does_not_leak_a_dispatch_slot() {
    use crate::app_state::action::NetworkTier;

    let mut backend = BarrierBackend::new();
    let dir = std::env::temp_dir().join(format!(
        "whalerein-slot-retry-{}",
        crate::util::random_id(8)
    ));
    std::fs::create_dir_all(&dir).expect("temp dir");
    backend.attachment_cache_dir = Some(dir);
    let first = Arc::new(tokio::sync::Notify::new());
    let second = Arc::new(tokio::sync::Notify::new());
    backend.download_gates =
        std::sync::Mutex::new(vec![Arc::clone(&first), Arc::clone(&second)].into());
    let backend = Arc::new(backend);
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");
    let ensure = |reference: &str| AppAction::EnsureAttachmentCached {
        session: session.clone(),
        cache_key: "retried".to_owned(),
        attachment_ref: reference.to_owned(),
        media_type: "image/png".to_owned(),
        name: "retried.png".to_owned(),
        size: 1024,
        network_tier: NetworkTier::Unconstrained,
        manual: true,
    };
    controller
        .dispatch(ensure("ref-one"))
        .await
        .expect("first ensure");
    wait_until(&controller, |_| {
        backend
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 1
    })
    .await;

    // The user cancels the placeholder and retries before the first transfer
    // settles. The retry replaces the tracked task for the same stable key.
    controller
        .dispatch(AppAction::CancelAttachment {
            session: session.clone(),
            attachment_ref: "ref-one".to_owned(),
        })
        .await
        .expect("cancel");
    controller.dispatch(ensure("ref-two")).await.expect("retry");
    wait_until(&controller, |_| {
        backend
            .download_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            == 2
    })
    .await;

    // Both tasks settle. The stale one no longer owns the tracked task, but its
    // dispatch slot is still Core's to release.
    first.notify_one();
    second.notify_one();
    wait_until(&controller, |controller| {
        controller
            .shared
            .update(|state| state.attachments.get(&session, "retried").cloned())
            .is_some_and(|transfer| transfer.state == TransferState::Completed)
    })
    .await;
    // Let the stale task observe the replacement and settle.
    tokio::time::sleep(Duration::from_millis(50)).await;
    let running = controller
        .shared
        .update(|state| state.attachments.running_count());
    assert_eq!(
        running, 0,
        "a superseded dispatch must release its slot so the concurrency budget cannot leak"
    );
}

#[tokio::test]
async fn a_memory_only_client_rejects_an_uncacheable_ensure_instead_of_spinning() {
    use crate::app_state::action::NetworkTier;

    // No attachment cache directory: Core cannot own the bytes, so an ensure
    // that would otherwise report success must tell the shell instead of
    // leaving the row on a loading placeholder forever.
    let backend = Arc::new(BarrierBackend::new());
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let error = controller
        .dispatch(AppAction::EnsureAttachmentCached {
            session: SessionRef::new("host-local", "session-idle"),
            cache_key: "uncacheable".to_owned(),
            attachment_ref: "ref-uncacheable".to_owned(),
            media_type: "image/png".to_owned(),
            name: "demo.png".to_owned(),
            size: 12,
            network_tier: NetworkTier::Unconstrained,
            manual: true,
        })
        .await
        .expect_err("a client without a cache directory cannot download the attachment");
    assert_eq!(error.code, ErrorCode::Unsupported);
}

// -- BP-024: expired attachment-handle refresh across error variants and pages --

/// One scripted history page for the attachment-refresh walk.
fn bp024_page(
    messages: Vec<crate::conversation::ConversationMessage>,
    continuation: Option<&str>,
) -> crate::api::CoreResult<crate::history::HistoryPage> {
    Ok(crate::history::HistoryPage {
        source: crate::history::HistorySource::Online,
        projection: "projection-1".into(),
        complete: continuation.is_none(),
        messages,
        activities: Vec::new(),
        continuation: continuation.map(|value| value.parse().expect("continuation")),
    })
}

/// One committed user message carrying a single attachment occurrence.
fn bp024_attachment_message(
    message_id: &str,
    cache_key: &str,
    attachment_ref: &str,
) -> crate::conversation::ConversationMessage {
    crate::conversation::ConversationMessage {
        message_id: message_id.into(),
        role: crate::conversation::MessageRole::User,
        blocks: vec![crate::conversation::ContentBlock {
            block_id: format!("{message_id}:att"),
            content: Some(crate::conversation::content_block::Content::Attachment(
                crate::conversation::content_block::AttachmentContent {
                    media_type: "image/png".into(),
                    name: format!("{message_id}.png"),
                    size: 12,
                    available: true,
                    attachment_ref: attachment_ref.into(),
                    cache_key: cache_key.into(),
                    width: 0,
                    height: 0,
                },
            )),
        }],
        authored_at_unix_ms: 10,
        delivery_id: None,
    }
}

fn bp024_download_outcome(reference: &str) -> crate::api::DownloadOutcome {
    crate::api::DownloadOutcome {
        path: std::path::PathBuf::from(format!("/cache/{reference}.png")),
        name: format!("{reference}.png"),
        bytes: 12,
        sha256: "deadbeef".into(),
        media_type: "image/png".into(),
        verified: true,
    }
}

/// Seed the inline-images scenario (which owns committed image attachments in
/// its transcript) and point the controller at an isolated attachment cache.
fn bp024_refresh_controller(
    mut backend: BarrierBackend,
    dir: &std::path::Path,
) -> (Arc<AppController>, Arc<BarrierBackend>) {
    let scenario = crate::app_state::scenario::scenario_by_id("conversation.inline-images")
        .expect("inline-images scenario");
    let cache_dir = dir.join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    backend.attachment_cache_dir = Some(cache_dir);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.inline-images".to_owned()),
    ));
    controller.seed(&scenario);
    (controller, backend)
}

fn bp024_ensure_action(session: &SessionRef, cache_key: &str, attachment_ref: &str) -> AppAction {
    AppAction::EnsureAttachmentCached {
        session: session.clone(),
        cache_key: cache_key.to_owned(),
        attachment_ref: attachment_ref.to_owned(),
        media_type: "image/png".to_owned(),
        name: "run-0.png".to_owned(),
        size: 12,
        network_tier: crate::app_state::action::NetworkTier::Unconstrained,
        manual: true,
    }
}

/// Wait for one transfer row to leave its active state, addressing it by its
/// stable key or occurrence reference (legacy rows keep an empty cache key).
async fn bp024_wait_terminal(controller: &AppController, stable_key: &str, occurrence_ref: &str) {
    wait_until(controller, |controller| {
        all(controller)
            .attachments
            .transfers
            .iter()
            .any(|transfer| {
                (transfer.cache_key == stable_key || transfer.attachment_ref == occurrence_ref)
                    && matches!(
                        transfer.state,
                        TransferState::Completed | TransferState::Failed | TransferState::Cancelled
                    )
            })
    })
    .await;
}

fn bp024_transfer(
    controller: &AppController,
    stable_key: &str,
    occurrence_ref: &str,
) -> crate::app_state::snapshot::AttachmentTransfer {
    all(controller)
        .attachments
        .transfers
        .into_iter()
        .find(|transfer| {
            transfer.cache_key == stable_key || transfer.attachment_ref == occurrence_ref
        })
        .expect("attachment transfer")
}

fn bp024_latest_ref(controller: &AppController, session: &SessionRef, key: &str) -> Option<String> {
    controller.shared.update(|state| {
        state
            .attachments
            .latest_ref(session, key)
            .map(str::to_owned)
    })
}

fn bp024_timeline_attachment_ref(controller: &AppController, cache_key: &str) -> Option<String> {
    conversation(controller)
        .timeline
        .iter()
        .flat_map(|item| item.blocks.iter())
        .find_map(|block| match &block.payload {
            crate::app_state::snapshot::BlockPayload::Attachment {
                cache_key: key,
                reference,
                ..
            } if key == cache_key => Some(reference.clone()),
            _ => None,
        })
}

/// The download task must settle exactly once: no dispatch slot and no tracked
/// task may remain after a refresh, retry or failure.
async fn bp024_assert_no_leaked_work(controller: &AppController) {
    wait_until(controller, |controller| {
        controller
            .shared
            .update(|state| state.attachments.running_count())
            == 0
            && controller
                .shared
                .downloads
                .lock()
                .expect("download lock")
                .is_empty()
    })
    .await;
    assert_eq!(
        controller
            .shared
            .update(|state| state.attachments.running_count()),
        0,
        "a settled refresh/retry must release its dispatch slot"
    );
    assert!(
        controller
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .is_empty(),
        "a settled refresh/retry must drop its tracked download task"
    );
}

#[tokio::test]
async fn bp024_host_expired_handle_is_refreshed_and_download_retried() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::Expired),
            message: "attachment handle has expired".into(),
        }),
        Ok(bp024_download_outcome("att-inline-1-fresh")),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        bp024_page(
            vec![bp024_attachment_message(
                "m-fresh",
                "cache-att-inline-1",
                "att-inline-1-fresh",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        2,
        "a Hub-expired handle must trigger exactly one history refresh and one retry download"
    );
    assert_eq!(
        *backend
            .download_references
            .lock()
            .expect("download references"),
        vec!["att-inline-1".to_owned(), "att-inline-1-fresh".to_owned()],
        "the retry must send the freshly sealed handle, never the expired one"
    );
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        1,
        "the target sits on the latest page, so one history read is enough"
    );
    assert_eq!(
        *backend
            .history_continuations
            .lock()
            .expect("history continuations"),
        vec![None],
        "the latest page is read without a continuation"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(
        transfer.state,
        TransferState::Completed,
        "the refreshed download must settle as a verified local copy: {:?}",
        transfer.error
    );
    assert!(transfer.verified);
    assert!(transfer.error.is_none());
    assert_eq!(
        bp024_latest_ref(&controller, &session, "cache-att-inline-1").as_deref(),
        Some("att-inline-1-fresh"),
        "the freshly sealed handle must be remembered for later retries"
    );
    assert_eq!(
        bp024_timeline_attachment_ref(&controller, "cache-att-inline-1").as_deref(),
        Some("att-inline-1-fresh"),
        "the rendered transcript occurrence must also carry the fresh handle"
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_refresh_walks_continuations_to_an_older_page() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    // Use `Api` Expired so the older-page walk is proven independently of the
    // Host-variant trigger covered by the previous test.
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::Expired),
            message: "attachment transfer has expired".into(),
        }),
        Ok(bp024_download_outcome("att-inline-1-fresh")),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        // Latest page: no occurrence of the expired stable content key.
        bp024_page(
            vec![bp024_attachment_message(
                "m-latest",
                "cache-other",
                "other-fresh",
            )],
            Some("cursor-older"),
        ),
        // Older page reached through the continuation: the fresh handle.
        bp024_page(
            vec![bp024_attachment_message(
                "m-older",
                "cache-att-inline-1",
                "att-inline-1-fresh",
            )],
            Some("cursor-oldest"),
        ),
        // A still older page must not be fetched after the target is found.
        bp024_page(
            vec![bp024_attachment_message(
                "m-oldest",
                "cache-att-inline-1",
                "att-inline-1-stale-older",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        2,
        "the attachment found on an older page must be downloaded again with its fresh handle"
    );
    assert_eq!(
        *backend
            .download_references
            .lock()
            .expect("download references"),
        vec!["att-inline-1".to_owned(), "att-inline-1-fresh".to_owned()]
    );
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        2,
        "the bounded walk must follow the continuation and stop once the target page is read"
    );
    assert_eq!(
        *backend
            .history_continuations
            .lock()
            .expect("history continuations"),
        vec![None, Some("cursor-older".to_owned())],
        "the second read must carry the latest page's continuation token"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(
        transfer.state,
        TransferState::Completed,
        "the older-page refresh must settle as a verified local copy: {:?}",
        transfer.error
    );
    assert!(transfer.verified);
    assert_eq!(
        bp024_latest_ref(&controller, &session, "cache-att-inline-1").as_deref(),
        Some("att-inline-1-fresh")
    );
    assert_eq!(
        bp024_timeline_attachment_ref(&controller, "cache-att-inline-1").as_deref(),
        Some("att-inline-1-fresh")
    );
    assert_eq!(
        bp024_latest_ref(&controller, &session, "cache-other").as_deref(),
        Some("other-fresh"),
        "fresh handles on scanned pages are remembered too"
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_n_minus_one_hub_not_found_gets_one_refresh_attempt() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    // Before #252, the Hub reported an expired sealed handle as a generic
    // invalid-handle `not_found` Host error. New Core gives it one re-seal
    // attempt instead of leaving an upgraded app stuck against an N-1 Hub.
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::NotFound),
            message: "attachment handle is invalid or expired".into(),
        }),
        Ok(bp024_download_outcome("att-inline-1-fresh")),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        bp024_page(
            vec![bp024_attachment_message(
                "m-fresh",
                "cache-att-inline-1",
                "att-inline-1-fresh",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        2,
        "an N-1 Hub `not_found` handle failure must get one re-seal retry"
    );
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        1,
        "the retry reads history once, bounded to the same page walk"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(
        transfer.state,
        TransferState::Completed,
        "the fresh handle must make the N-1 retry succeed: {:?}",
        transfer.error
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_refresh_walk_is_bounded_by_page_budget() {
    use std::sync::atomic::Ordering;
    const PAGE_BUDGET: usize = 8;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut pages = std::collections::VecDeque::new();
    for index in 0..(PAGE_BUDGET + 4) {
        let continuation = format!("cursor-{}", index + 1);
        pages.push_back(bp024_page(
            vec![bp024_attachment_message(
                &format!("m-{index}"),
                &format!("cache-other-{index}"),
                &format!("other-fresh-{index}"),
            )],
            Some(&continuation),
        ));
    }
    let mut backend = BarrierBackend::new();
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::Expired),
            message: "attachment handle has expired".into(),
        }),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(pages));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        PAGE_BUDGET,
        "a refresh walk with no matching occurrence must stop at the page budget, not scan all history"
    );
    let requested = backend
        .history_continuations
        .lock()
        .expect("history continuations")
        .clone();
    assert_eq!(requested.len(), PAGE_BUDGET);
    assert_eq!(requested[0], None);
    for (index, continuation) in requested.iter().enumerate().skip(1) {
        assert_eq!(
            continuation.as_deref(),
            Some(format!("cursor-{index}").as_str()),
            "each walk step must carry the previous page's continuation"
        );
    }
    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        1,
        "without a fresh handle for the stable key there is no second download"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(transfer.state, TransferState::Failed);
    assert_eq!(
        transfer.error.as_ref().map(|error| error.code),
        Some(ErrorCode::Unavailable),
        "the original Host `expired` error stays surfaced when the bounded walk misses"
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_history_error_still_settles_and_releases_the_slot() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Host {
            code: Some(whalerein_proto::ErrorCode::Expired),
            message: "attachment handle has expired".into(),
        }),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Unavailable(
            "history read failed".into(),
        )),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(backend.download_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        1,
        "the refresh must attempt the history read once and stop on its error"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(transfer.state, TransferState::Failed);
    assert_eq!(
        transfer.error.as_ref().map(|error| error.code),
        Some(ErrorCode::Unavailable),
        "a failed refresh must surface the original expired-handle error"
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_timeout_download_is_not_refreshed() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Timeout),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        bp024_page(
            vec![bp024_attachment_message(
                "m-fresh",
                "cache-att-inline-1",
                "att-inline-1-fresh",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(backend.download_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        0,
        "a timeout is not an expired handle and must not start a history refresh"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(transfer.state, TransferState::Failed);
    assert_eq!(
        transfer.error.as_ref().map(|error| error.code),
        Some(ErrorCode::Timeout)
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_local_not_found_is_not_mistaken_for_a_stale_handle() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    // A relay object read 404 arrives as local `CoreError::NotFound`, not a
    // preserved Host/Source/Api `not_found` code; refreshing the handle cannot
    // recover a missing object, so it must not add a history read and retry.
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::NotFound(
            "attachment object is missing".into(),
        )),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        bp024_page(
            vec![bp024_attachment_message(
                "m-fresh",
                "cache-att-inline-1",
                "att-inline-1-fresh",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(
            &session,
            "cache-att-inline-1",
            "att-inline-1",
        ))
        .await
        .expect("ensure attachment");
    bp024_wait_terminal(&controller, "cache-att-inline-1", "att-inline-1").await;

    assert_eq!(backend.download_calls.load(Ordering::SeqCst), 1);
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        0,
        "a local relay 404 is not a Hub handle-expiry signal"
    );
    let transfer = bp024_transfer(&controller, "cache-att-inline-1", "att-inline-1");
    assert_eq!(transfer.state, TransferState::Failed);
    assert_eq!(
        transfer.error.as_ref().map(|error| error.code),
        Some(ErrorCode::NotFound)
    );
    bp024_assert_no_leaked_work(&controller).await;
}

#[tokio::test]
async fn bp024_legacy_empty_cache_key_stays_report_only() {
    use std::sync::atomic::Ordering;
    let dir = tempfile::tempdir().expect("tempdir");
    let mut backend = BarrierBackend::new();
    backend.download_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        Err(crate::api::CoreError::Api {
            code: Some(whalerein_proto::ErrorCode::Expired),
            message: "attachment transfer has expired".into(),
        }),
    ])));
    backend.history_script = Some(std::sync::Mutex::new(std::collections::VecDeque::from([
        bp024_page(
            vec![bp024_attachment_message("m-legacy", "", "att-legacy-fresh")],
            Some("cursor-older"),
        ),
        bp024_page(
            vec![bp024_attachment_message(
                "m-legacy-old",
                "",
                "att-legacy-older",
            )],
            None,
        ),
    ])));
    let (controller, backend) = bp024_refresh_controller(backend, dir.path());
    let session = SessionRef::new("host-local", "session-inline-images");
    controller
        .dispatch(bp024_ensure_action(&session, "", "att-legacy-old"))
        .await
        .expect("ensure legacy attachment");
    bp024_wait_terminal(&controller, "att-legacy-old", "att-legacy-old").await;

    assert_eq!(
        backend.download_calls.load(Ordering::SeqCst),
        1,
        "a Host without a stable cache_key cannot correlate the rotated handle"
    );
    assert_eq!(
        backend.history_calls.load(Ordering::SeqCst),
        1,
        "a legacy row keeps the single latest-page read and does not walk older pages"
    );
    assert_eq!(
        *backend
            .history_continuations
            .lock()
            .expect("history continuations"),
        vec![None]
    );
    let transfer = bp024_transfer(&controller, "att-legacy-old", "att-legacy-old");
    assert_eq!(
        transfer.state,
        TransferState::Failed,
        "without a local stable identity the retry stays report-only"
    );
    assert_eq!(
        transfer.error.as_ref().map(|error| error.code),
        Some(ErrorCode::Unavailable)
    );
    bp024_assert_no_leaked_work(&controller).await;
}

// -- BP-025: runtime uncertain sends must not swallow Stop or latch the gate --

#[tokio::test]
async fn bp025_post_timeout_stop_dispatches_one_interrupt_rpc() {
    use std::sync::atomic::Ordering;
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_task = spawn_send(&controller, "in flight", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(
        conversation(&controller).command.status,
        AppCommandStatus::Uncertain,
        "precondition: the timed-out send projects as uncertain"
    );
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        0,
        "precondition: no stop has been requested yet"
    );

    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("stop after timeout");
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "a Stop after a runtime send timeout must dispatch a real interrupt RPC, not be swallowed"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .as_slice(),
        ["session-1".to_owned()],
        "the interrupt must target the conversation that timed out"
    );
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "the post-timeout stop must be dispatched exactly once"
    );
    assert!(
        !conversation(&controller).composer.interrupting,
        "the settled interrupt must clear the interrupting projection"
    );
}

#[tokio::test]
async fn bp025_uncertain_receipt_stop_dispatches_one_interrupt_rpc() {
    use std::sync::atomic::Ordering;
    let mut backend = BarrierBackend::new();
    backend.send_status = crate::api::OnlineStatus::Unknown;
    backend.send_message_id = false;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-2");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_task = spawn_send(&controller, "maybe applied", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    send_task
        .await
        .expect("join send")
        .expect("uncertain receipt");
    let conv = conversation(&controller);
    assert_eq!(conv.command.status, AppCommandStatus::Uncertain);
    assert!(conv
        .timeline
        .iter()
        .any(|item| item.state == ItemState::Uncertain));
    assert_eq!(backend.interrupt_calls.load(Ordering::SeqCst), 0);

    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("stop after uncertain receipt");
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "a Stop after an Uncertain command receipt must dispatch a real interrupt RPC"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .as_slice(),
        ["session-2".to_owned()]
    );
}

#[tokio::test]
async fn bp025_timeout_persists_uncertain_and_reopen_preserves_it() {
    use std::sync::atomic::Ordering;
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-3");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_task = spawn_send(&controller, "in flight", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Uncertain { .. }
        ),
        "a timed-out send must persist as Uncertain, not a terminal Failed row: {:?}",
        saved[0].state
    );

    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen");
    let reopened = conversation(&controller);
    assert_eq!(
        reopened.command.status,
        AppCommandStatus::Uncertain,
        "reopening must hydrate the timed-out send as uncertain, not as a definitive rejection"
    );
    assert!(
        reopened
            .timeline
            .iter()
            .any(|item| item.state == ItemState::Uncertain),
        "the reopened transcript must keep the uncertain bubble: {:?}",
        reopened.timeline
    );

    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("stop after reopen");
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "a Stop after reopening a persisted uncertain send must dispatch a real interrupt RPC"
    );
    assert_eq!(
        backend
            .interrupt_sessions
            .lock()
            .expect("interrupt sessions")
            .as_slice(),
        ["session-3".to_owned()]
    );
}

#[tokio::test]
async fn bp025_pre_armed_stop_survives_timeout_and_direct_stop_consumes_it_once() {
    use crate::app_state::stores::outbox::OutboxState;
    use std::sync::atomic::Ordering;
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::Timeout;
    // The late recovered accepted proof is scripted up front; the fake fills
    // in the operation identity from the recovery request.
    backend.recovery_result = Some(crate::app_state::backend::SendFollowResult {
        operation_id: String::new(),
        session: crate::api::SessionKey {
            host_id: "host".into(),
            session_id: "session-4".into(),
        },
        reply: None,
        receipt: Some(crate::api::CommandHandle {
            request_id: "req-recovered".into(),
            command_id: "cmd-recovered".into(),
            status: crate::api::OnlineStatus::Succeeded,
            message_id: Some("msg-session-4".into()),
            delivery_id: None,
            model_selection: None,
            lifecycle_receipt: None,
            question_receipt: None,
        }),
        message: None,
        read_error: None,
    });
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-4");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");

    let send_task = spawn_send(&controller, "in flight", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    // The user taps Stop while the send RPC is in flight: it is deferred on
    // both the live send and the durable outbox entry.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("defer interrupt");
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        0,
        "a pre-receipt stop must wait for the send to be proven"
    );
    let armed = outbox_snapshot(&backend);
    assert_eq!(armed.len(), 1);
    assert!(
        armed[0].interrupt_after_send,
        "precondition: the deferred stop is armed on the persisted send"
    );

    backend.send_release.notify_one();
    let error = send_task
        .await
        .expect("join send")
        .expect_err("send times out");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        0,
        "a timeout alone is not accepted proof; the armed stop still waits"
    );
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(&saved[0].state, OutboxState::Uncertain { .. }),
        "the timed-out send must persist as Uncertain: {:?}",
        saved[0].state
    );
    assert!(
        saved[0].interrupt_after_send,
        "the pre-timeout armed stop must stay claimable for a late accepted proof"
    );

    // The user taps Stop again after the timeout: the unknown-outcome send
    // must not swallow it, and the direct stop consumes the persisted arming
    // so a later accepted proof cannot replay it.
    controller
        .dispatch(AppAction::Interrupt)
        .await
        .expect("direct stop after timeout");
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "the post-timeout Stop must dispatch a real interrupt RPC"
    );
    let after_stop = outbox_snapshot(&backend);
    assert_eq!(after_stop.len(), 1);
    assert!(
        matches!(&after_stop[0].state, OutboxState::Uncertain { .. }),
        "the send stays uncertain after the direct stop: {:?}",
        after_stop[0].state
    );
    assert!(
        !after_stop[0].interrupt_after_send,
        "the direct stop must consume the persisted deferred-stop arming"
    );
    assert!(
        after_stop[0].stop_dispatched,
        "the direct stop must be recorded as dispatched"
    );

    // A late recovered accepted proof must settle the send without sending a
    // second interrupt for the already-consumed stop.
    controller
        .dispatch(AppAction::RecoverRetainedSend {
            operation_id: after_stop[0].operation_id.clone(),
            follow: true,
        })
        .await
        .expect("recover accepted send");
    for _ in 0..32 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend.interrupt_calls.load(Ordering::SeqCst),
        1,
        "a late accepted proof must not replay the deferred stop consumed by the direct Stop"
    );
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "the recovered accepted proof must retire the uncertain outbox entry"
    );
}

// -- BP-026: partial/paged/cached baselines must not prove newness ----------

fn bp026_history_snapshot_event(
    session: &SessionRef,
    messages: Vec<crate::conversation::ConversationMessage>,
    complete: bool,
    continuation: Option<&str>,
) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs-bp026".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::HistorySnapshot(crate::api::HistorySnapshot {
            page: crate::history::HistoryPage {
                source: crate::history::HistorySource::Online,
                projection: "projection-bp026".into(),
                complete,
                messages,
                activities: Vec::new(),
                continuation: continuation.map(|value| value.parse().expect("continuation")),
            },
            continuity: crate::api::HistoryContinuity::Replacement,
        }),
    }
}

fn bp026_recent_user_rows() -> Vec<crate::conversation::ConversationMessage> {
    vec![
        committed_user_message_at("msg-recent-1", "recent one", 0),
        committed_user_message_at("msg-recent-2", "recent two", 0),
        committed_user_message_at("msg-recent-3", "recent three", 0),
    ]
}

/// Production cold open delivers a bounded latest page (30 cached / 100 online
/// / 384 KiB budget) with older history still unloaded. The baseline it
/// installs must not be recorded as complete: an older same-text message on a
/// later page/cache is older history, not proof that a failed send committed.
#[tokio::test]
async fn bp026_partial_first_page_baseline_is_recorded_incomplete() {
    let mut backend = BarrierBackend::new();
    backend.send_failure = SendFailure::HostRejected;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    controller.shared.apply_event(
        generation,
        bp026_history_snapshot_event(&session, bp026_recent_user_rows(), false, Some("older-1")),
    );
    stage_photo(
        &controller,
        &std::env::temp_dir().join("bp026-unused-photo.jpg"),
        "Camera-unused.jpg",
    )
    .await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1, "a failed send is retained for retry");
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Failed { .. }
        ),
        "precondition: a definitive rejection leaves a retryable failed entry: {:?}",
        saved[0].state
    );
    assert!(
        !saved[0].baseline_complete,
        "a baseline installed from a bounded latest page with older history unloaded must be recorded incomplete: {:?}",
        saved[0].baseline_user_ids
    );
}

#[tokio::test]
async fn bp026_partial_first_page_does_not_retire_failed_send_or_delete_photo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-partial.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_failure = SendFailure::HostRejected;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    // The common production open: a bounded latest page of 3 user messages,
    // `has_more` still set, and older history (including an authored=0
    // look-alike) not yet loaded.
    controller.shared.apply_event(
        generation,
        bp026_history_snapshot_event(&session, bp026_recent_user_rows(), false, Some("older-1")),
    );
    assert_eq!(
        user_rows(&controller).len(),
        3,
        "precondition: only the bounded latest page is visible"
    );
    stage_photo(&controller, &photo, "Camera-partial.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Failed { .. }
        ),
        "precondition: a definitive rejection leaves a retryable failed entry: {:?}",
        saved[0].state
    );

    // Reopen from a cached transcript that includes the previously unloaded
    // older page carrying the authored=0 look-alike.
    let mut cached = vec![committed_user_message_at("old-repeat", "repeat", 0)];
    cached.extend(bp026_recent_user_rows());
    *backend.cached_history.lock().expect("cached history") = Some(cached);
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen with the older cached page");

    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "an older look-alike outside the bounded first-page baseline must not retire the failed send: {saved:?}"
    );
    assert!(
        photo.is_file(),
        "the failed send's staged photo must survive the unloaded-page look-alike"
    );
}

/// Cached subset (<64 rows) is what an offline/cold-cache reopen paints from.
#[tokio::test]
async fn bp026_cached_subset_baseline_does_not_retire_failed_send_or_delete_photo() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-cached.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_failure = SendFailure::HostRejected;
    *backend.cached_history.lock().expect("cached history") = Some(bp026_recent_user_rows());
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open from cached subset");
    assert_eq!(
        user_rows(&controller).len(),
        3,
        "precondition: the cache paints three recent user rows"
    );
    stage_photo(&controller, &photo, "Camera-cached.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        matches!(
            &saved[0].state,
            crate::app_state::stores::outbox::OutboxState::Failed { .. }
        ),
        "precondition: a definitive rejection leaves a retryable failed entry: {:?}",
        saved[0].state
    );

    // The cached transcript later grows to include the older authored=0
    // look-alike that the subset did not hold when the send was submitted.
    let mut cached = vec![committed_user_message_at("old-repeat", "repeat", 0)];
    cached.extend(bp026_recent_user_rows());
    *backend.cached_history.lock().expect("cached history") = Some(cached);
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen from the larger cache");
    let saved = outbox_snapshot(&backend);
    assert_eq!(
        saved.len(),
        1,
        "an older authored=0 look-alike outside the cached-subset baseline must not retire the failed send: {saved:?}"
    );
    assert!(
        photo.is_file(),
        "the failed send's staged photo must survive the cached-subset look-alike"
    );
}

/// Control: when the cache row carries a trustworthy authored timestamp after
/// the submission, an incomplete baseline still retires the committed send.
#[tokio::test]
async fn bp026_timestamped_commit_still_retires_from_incomplete_baseline() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-ts.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_failure = SendFailure::HostRejected;
    *backend.cached_history.lock().expect("cached history") = Some(bp026_recent_user_rows());
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open from cached subset");
    stage_photo(&controller, &photo, "Camera-ts.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    assert_eq!(outbox_snapshot(&backend).len(), 1);

    let mut committed = bp026_recent_user_rows();
    committed.push(committed_user_message_at(
        "msg-new-commit",
        "repeat",
        NEW_COMMIT_AUTHORED_MS,
    ));
    *backend.cached_history.lock().expect("cached history") = Some(committed);
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen with the timestamped commit");
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "a newly committed message with a trustworthy timestamp after submission must still retire the failed send: {:?}",
        outbox_snapshot(&backend)
    );
}

/// Control: a genuinely complete online baseline still retires a newly
/// committed timestamp-less (authored=0) send.
#[tokio::test]
async fn bp026_complete_online_baseline_still_retires_a_timestampless_commit() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("Camera-complete.jpg");
    std::fs::write(&photo, b"fake-jpeg-bytes").expect("write photo");
    let cache_dir = dir.path().join("cache");
    std::fs::create_dir_all(&cache_dir).expect("cache dir");
    let mut backend = BarrierBackend::new();
    backend.attachment_cache_dir = Some(cache_dir);
    backend.send_failure = SendFailure::HostRejected;
    let (controller, backend) = barrier_scenario_controller(backend);
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    // The Host returns the whole session history in one complete online page.
    controller.shared.apply_event(
        generation,
        bp026_history_snapshot_event(&session, bp026_recent_user_rows(), true, None),
    );
    stage_photo(&controller, &photo, "Camera-complete.jpg").await;
    let send_task = spawn_send(&controller, "repeat", AppDeliveryChoice::Send);
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    let _ = send_task.await.expect("join send");
    let saved = outbox_snapshot(&backend);
    assert_eq!(saved.len(), 1);
    assert!(
        saved[0].baseline_complete,
        "precondition: a complete online history view is recorded as a complete baseline"
    );

    // A later authoritative online page now carries the newly committed
    // message, which the Codex-style adapter authors at 0.
    let mut committed = bp026_recent_user_rows();
    committed.push(committed_user_message_at("msg-new-repeat", "repeat", 0));
    controller.shared.apply_event(
        generation,
        bp026_history_snapshot_event(&session, committed, true, None),
    );
    settle_spawned_cleanup().await;
    assert!(
        outbox_snapshot(&backend).is_empty(),
        "a genuinely complete baseline must still retire the newly committed timestamp-less send: {:?}",
        outbox_snapshot(&backend)
    );
}

// -- BP-027: single-flight survives unavailable/live recovery interleavings --

fn bp027_snapshot_event(
    session: &SessionRef,
    messages: Vec<crate::conversation::ConversationMessage>,
    complete: bool,
    continuation: Option<&str>,
) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs-bp027".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::HistorySnapshot(crate::api::HistorySnapshot {
            page: crate::history::HistoryPage {
                source: crate::history::HistorySource::Online,
                projection: "proj".into(),
                complete,
                messages,
                activities: Vec::new(),
                continuation: continuation.map(|value| value.parse().expect("continuation")),
            },
            continuity: crate::api::HistoryContinuity::Replacement,
        }),
    }
}

fn bp027_history_unavailable_event(session: &SessionRef, code: &str) -> crate::api::SessionEvent {
    crate::api::SessionEvent {
        session: session.key(),
        observation_id: "obs-bp027-unavailable".into(),
        generation: 1,
        delivery: None,
        preview_range: None,
        payload: crate::api::SessionEventPayload::HistoryUnavailable {
            code: code.to_owned(),
        },
    }
}

fn bp027_older_in_flight(controller: &AppController) -> bool {
    controller
        .shared
        .state
        .lock()
        .expect("app state")
        .conversation
        .older_history_in_flight()
}

fn bp027_history_continuation(controller: &AppController) -> Option<String> {
    controller
        .shared
        .state
        .lock()
        .expect("app state")
        .conversation
        .history_continuation()
}

/// t1 begins an older-page read -> the cached timeline receives
/// HistoryUnavailable (clears `history.loading` while t1 is still pending) ->
/// live State restores Live. t1 still owns single-flight: a second Load
/// earlier must be a no-op and t1's page must still land.
#[tokio::test]
async fn bp027_unavailable_then_live_recovery_does_not_release_the_pending_older_read() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    controller.shared.apply_event(
        generation,
        bp027_snapshot_event(
            &session,
            vec![
                committed_user_message_at("m2", "two", 200),
                committed_user_message_at("m3", "three", 300),
            ],
            false,
            Some("older-page-1"),
        ),
    );
    assert!(
        conversation(&controller).history.can_load_older,
        "precondition: the partial first page offers Load earlier"
    );

    let first = tokio::spawn({
        let controller = Arc::clone(&controller);
        async move { controller.dispatch(AppAction::LoadOlderHistory).await }
    });
    backend.history_entered.notified().await;
    assert!(bp027_older_in_flight(&controller));
    assert!(conversation(&controller).history.loading);

    // The observation lane reports the history read failed while the timeline
    // still holds cached rows; the spinner is cleared but t1 is still on the wire.
    controller.shared.apply_event(
        generation,
        bp027_history_unavailable_event(&session, "host_offline"),
    );
    assert!(!conversation(&controller).history.loading);
    assert!(
        bp027_older_in_flight(&controller),
        "HistoryUnavailable clearing history.loading must not release the pending older-page request"
    );

    // Live traffic restores the conversation before t1's reply arrives.
    controller
        .shared
        .apply_event(generation, state_idle_event(&session));
    assert_eq!(
        conversation(&controller).availability,
        crate::app_state::snapshot::ConversationAvailability::Live
    );
    assert!(bp027_older_in_flight(&controller));
    assert!(
        !conversation(&controller).history.can_load_older,
        "no Load earlier affordance may be offered while the original read still owns the slot"
    );

    // A second tap (header button / scroll prefetch) must not start another RPC.
    controller
        .dispatch(AppAction::LoadOlderHistory)
        .await
        .expect("second Load earlier is a no-op");
    tokio::time::sleep(std::time::Duration::from_millis(80)).await;
    assert_eq!(
        backend
            .history_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a second Load earlier must not start a second read while the original still owns the slot"
    );

    // Release the original read; its page must be applied, not dropped.
    backend.history_release.notify_waiters();
    first.await.expect("join first").expect("first load");
    let snap = conversation(&controller);
    assert!(!snap.history.loading);
    assert!(!bp027_older_in_flight(&controller));
    let ids: Vec<&str> = snap
        .timeline
        .iter()
        .map(|item| item.item_id.as_str())
        .collect();
    assert!(
        ids.contains(&"session-idle-old"),
        "the original older-page response must still apply after live recovery: {ids:?}"
    );
    assert!(
        ids.contains(&"m2") && ids.contains(&"m3"),
        "the already-loaded newer rows must stay: {ids:?}"
    );
    assert_eq!(
        backend
            .history_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "exactly one older-page read was issued"
    );
}

/// If a newer older-page request does start (after a window replacement
/// invalidated t1), t1's late response must not clear t2's loading/slot or
/// drop t2's page.
///
/// the barrier fake serves a distinct page, continuation and next
/// cursor for each requested continuation, and each request has its own
/// release gate. t1 (c30) is released and fully awaited while t2 (c60) stays
/// gated, so the intermediate slot/loading/continuation checks are
/// deterministic (no sleep race), and the final page must carry t2's own
/// marker `session-idle-old-c60` with t1's `session-idle-old-c30` absent.
#[tokio::test]
async fn bp027_stale_older_response_cannot_drop_the_newer_requests_page() {
    let mut backend = BarrierBackend::new();
    backend.history_pages_by_continuation = true;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(backend.clone()));
    let session = SessionRef::new("host", "session-idle");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    let generation = current_generation(&controller);
    controller.shared.apply_event(
        generation,
        bp027_snapshot_event(
            &session,
            vec![committed_user_message_at("m30", "thirty", 300)],
            false,
            Some("c30"),
        ),
    );

    let first = tokio::spawn({
        let controller = Arc::clone(&controller);
        async move { controller.dispatch(AppAction::LoadOlderHistory).await }
    });
    backend.history_entered.notified().await;
    assert_eq!(
        bp027_history_continuation(&controller).as_deref(),
        Some("c30"),
        "t1 must be requested with the first window's continuation"
    );

    // A fresh authoritative replacement window arrives while t1 is still on the
    // wire; it invalidates t1 and gives the user a new Load earlier.
    controller.shared.apply_event(
        generation,
        bp027_snapshot_event(
            &session,
            vec![committed_user_message_at("m60", "sixty", 600)],
            false,
            Some("c60"),
        ),
    );
    assert!(!bp027_older_in_flight(&controller));
    assert!(conversation(&controller).history.can_load_older);

    let second = tokio::spawn({
        let controller = Arc::clone(&controller);
        async move { controller.dispatch(AppAction::LoadOlderHistory).await }
    });
    // Wait for t2 to reach the backend before releasing either response.
    let deadline = tokio::time::Instant::now() + std::time::Duration::from_secs(5);
    while backend
        .history_calls
        .load(std::sync::atomic::Ordering::SeqCst)
        < 2
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the fresh Load earlier never reached the backend"
        );
        tokio::time::sleep(std::time::Duration::from_millis(5)).await;
    }
    assert_eq!(
        bp027_history_continuation(&controller).as_deref(),
        Some("c60"),
        "t2 must be requested with the replacement window's continuation"
    );
    assert!(bp027_older_in_flight(&controller));
    assert!(conversation(&controller).history.loading);

    // Release only the stale t1 response (c30) and await its dispatch to
    // completion while t2 is still held at the backend gate. `first.await`
    // proves t1's response has been fully processed before the assertions.
    backend.release_history_continuation("c30");
    first
        .await
        .expect("join first")
        .expect("a superseded older-page read resolves without surfacing its stale page");
    assert!(
        bp027_older_in_flight(&controller),
        "the stale response must not clear the newer request's slot"
    );
    assert!(
        conversation(&controller).history.loading,
        "the stale response must not clear the newer request's loading state"
    );
    assert_eq!(
        bp027_history_continuation(&controller).as_deref(),
        Some("c60"),
        "the stale response must not replace the newer request's continuation window"
    );
    let pending_snap = conversation(&controller);
    let while_t2_pending: Vec<&str> = pending_snap
        .timeline
        .iter()
        .map(|item| item.item_id.as_str())
        .collect();
    assert!(
        !while_t2_pending.contains(&"session-idle-old-c30"),
        "the stale request's distinct page must not be spliced while t2 owns the slot: {while_t2_pending:?}"
    );
    assert!(
        while_t2_pending.contains(&"m60"),
        "the replacement window stays while t2 is still pending: {while_t2_pending:?}"
    );

    // Now release t2's own response (c60); its distinct page must be applied
    // and must not have been dropped by the stale completion.
    backend.release_history_continuation("c60");
    second.await.expect("join second").expect("second load");
    let snap = conversation(&controller);
    assert!(!snap.history.loading, "the newer request settled cleanly");
    assert!(!bp027_older_in_flight(&controller));
    let ids: Vec<&str> = snap
        .timeline
        .iter()
        .map(|item| item.item_id.as_str())
        .collect();
    assert!(
        ids.contains(&"session-idle-old-c60"),
        "the newer request's own distinct older page must not be dropped: {ids:?}"
    );
    assert!(
        !ids.contains(&"session-idle-old-c30"),
        "the stale request's distinct older page must never be applied: {ids:?}"
    );
    assert!(
        ids.contains(&"m60"),
        "the replacement window stays: {ids:?}"
    );
    assert_eq!(
        bp027_history_continuation(&controller).as_deref(),
        Some("next-c60"),
        "the applied page's next cursor must come from t2's response"
    );
}

// ---------------------------------------------------------------------------
// session-list page commits must not wait on the Host agent catalog
// ---------------------------------------------------------------------------

fn bp041_agent(id: &str, name: &str, online: bool) -> crate::api::SourceInstance {
    crate::api::SourceInstance {
        agent_id: id.into(),
        product: "dsh".into(),
        name: name.into(),
        profile: "default".into(),
        status: if online { "online" } else { "offline" }.into(),
        conflict: false,
        sessions: 1,
        clients: 1,
        last_seen_unix_ms: 1,
        current_instance_id: None,
        availability: if online {
            crate::api::SourceAvailability::Online
        } else {
            crate::api::SourceAvailability::Offline
        },
        capabilities: Default::default(),
        checked: true,
        store_scope: "shared".into(),
    }
}

fn bp041_summary(
    id: &str,
    title: &str,
    updated_at_unix_ms: i64,
    instance_id: &str,
) -> crate::api::SessionSummary {
    crate::api::SessionSummary {
        session_id: id.into(),
        title: title.into(),
        cwd: "/work".into(),
        created_at_unix_ms: 1,
        updated_at_unix_ms,
        running: false,
        agent_available: true,
        blank: false,
        parent_session_id: String::new(),
        origin: String::new(),
        history_cursor: String::new(),
        source_capabilities: None,
        queued_prompts: 0,
        archived: false,
        instance_id: instance_id.into(),
        needs_confirmation: false,
    }
}

fn bp041_list(
    sessions: Vec<crate::api::SessionSummary>,
    complete: bool,
    next_cursor: Option<&str>,
) -> crate::api::SessionList {
    crate::api::SessionList {
        sessions,
        source: "remote".into(),
        complete,
        next_cursor: next_cursor.map(str::to_owned),
        archived_count: 0,
        workspaces: Vec::new(),
    }
}

fn bp041_ids(snapshot: &crate::app_state::snapshot::SessionListSnapshot) -> Vec<String> {
    snapshot
        .rows
        .iter()
        .map(|row| row.session_id.clone())
        .collect()
}

fn bp041_events_since(backend: &BarrierBackend, from: usize) -> Vec<String> {
    backend.session_events.lock().expect("session events")[from..].to_vec()
}

async fn bp041_wait_for(
    backend: &BarrierBackend,
    controller: &AppController,
    what: &str,
    predicate: impl Fn(&BarrierBackend, &AppController) -> bool,
) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        if predicate(backend, controller) {
            return;
        }
        assert!(
            tokio::time::Instant::now() < deadline,
            "timed out waiting for {what}; events={:?}",
            backend
                .session_events
                .lock()
                .expect("session events")
                .as_slice()
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
}

/// Load-more already fetched its page, but the unrelated `ListSources` Host
/// RPC is slow. The page rows, cursor and loading state must be committed as
/// soon as the page returns; the fresh agent catalog reconciles afterwards.
#[tokio::test]
async fn bp041_load_more_commits_page_while_agent_catalog_is_gated() {
    let agents_entered = Arc::new(tokio::sync::Notify::new());
    let agents_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(bp041_list(
        vec![bp041_summary("session-1", "One", 200, "agent-1")],
        false,
        Some("cursor-1"),
    ));
    backend.session_more = Some(bp041_list(
        vec![bp041_summary("session-2", "Two", 100, "agent-2")],
        false,
        Some("cursor-2"),
    ));
    backend.session_agents_hold_call = Some(1);
    backend.session_agents_entered = Some(Arc::clone(&agents_entered));
    backend.session_agents_release = Some(Arc::clone(&agents_release));
    backend
        .session_agents_script
        .lock()
        .expect("session agents script")
        .extend([
            Ok(vec![
                bp041_agent("agent-1", "Agent one", true),
                bp041_agent("agent-2", "Agent two", true),
            ]),
            Ok(vec![
                bp041_agent("agent-1", "Agent one", true),
                bp041_agent("agent-2", "Agent two fresh", true),
            ]),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("page one");
    let initial = all(&controller).session_list;
    assert_eq!(bp041_ids(&initial), ["session-1"]);
    assert_eq!(
        initial
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["Agent one", "Agent two"]
    );
    assert!(initial.has_more);
    assert_eq!(backend.session_agents_calls.load(Ordering::SeqCst), 1);
    let events_before = backend.session_events.lock().expect("session events").len();

    let load_more = tokio::spawn({
        let controller = controller.clone();
        async move {
            controller
                .dispatch(AppAction::LoadMoreSessions {
                    host_id: "host-local".into(),
                })
                .await
        }
    });
    agents_entered.notified().await;
    // Whether the catalog RPC started before or after the page RPC, the page
    // has now returned while the catalog remains held at the gate.
    bp041_wait_for(
        &backend,
        &controller,
        "the second page request to complete",
        |backend, _| backend.session_page_completed.load(Ordering::SeqCst) >= 2,
    )
    .await;
    bp041_wait_for(
        &backend,
        &controller,
        "the returned second page to be committed while the agent catalog is gated",
        |_, controller| {
            all(controller)
                .session_list
                .rows
                .iter()
                .any(|row| row.session_id == "session-2")
        },
    )
    .await;

    let gated = all(&controller).session_list;
    let events = bp041_events_since(&backend, events_before);
    let pos = |name: &str| events.iter().position(|event| event == name);
    let agents_start = pos("agents_start:1");
    let page_done = pos("page_done:1");
    let agents_done = pos("agents_done:1");
    assert!(
        agents_start.is_some() && page_done.is_some(),
        "missing call events: {events:?}"
    );
    assert_eq!(
        agents_done, None,
        "the agent catalog must still be held at the gate when rows are checked"
    );
    assert!(
        agents_start < page_done,
        "the agent catalog read must start no later than the page response so \
         the two Host RPCs overlap; events={events:?}"
    );
    assert_eq!(
        bp041_ids(&gated),
        ["session-1", "session-2"],
        "the already-fetched second page must be committed while the unrelated \
         agent catalog RPC is pending; events={events:?}"
    );
    assert!(
        !gated.loading_more,
        "load-more finished for the committed page"
    );
    assert!(
        gated.has_more,
        "the page's next cursor must already be committed"
    );
    assert!(!gated.complete);
    assert!(gated.error.is_none());
    assert_eq!(
        gated
            .rows
            .iter()
            .find(|row| row.session_id == "session-2")
            .and_then(|row| row.agent_name.as_deref()),
        Some("Agent two"),
        "the committed page initially uses the already-loaded agent summaries"
    );

    agents_release.notify_one();
    load_more
        .await
        .expect("load-more task")
        .expect("load-more result");
    let settled = all(&controller).session_list;
    assert_eq!(bp041_ids(&settled), ["session-1", "session-2"]);
    let mut unique = bp041_ids(&settled);
    unique.sort();
    unique.dedup();
    assert_eq!(
        unique.len(),
        2,
        "no duplicate rows after agent reconciliation"
    );
    assert_eq!(
        settled
            .rows
            .iter()
            .map(|row| (row.session_id.as_str(), row.agent_name.as_deref()))
            .collect::<Vec<_>>(),
        [
            ("session-1", Some("Agent one")),
            ("session-2", Some("Agent two fresh")),
        ],
        "deferred agent reconciliation re-decorates committed rows in place"
    );
    assert_eq!(
        settled
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["Agent one", "Agent two fresh"]
    );
    assert!(settled.has_more);
    assert!(!settled.complete);
    assert!(!settled.loading_more);
    assert!(settled.error.is_none());
    assert_eq!(
        backend
            .session_page_cursors
            .lock()
            .expect("cursors")
            .as_slice(),
        [None, Some("cursor-1".to_owned())]
    );
    assert_eq!(backend.session_page_calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.session_agents_calls.load(Ordering::SeqCst), 2);
}

/// Initial load / pull-to-refresh already started both RPCs, but the fresh
/// page waited for a slow agent catalog before replacing the visible rows.
/// The page must commit as soon as it returns; the catalog then updates the
/// existing rows without losing the new cursor.
#[tokio::test]
async fn bp041_refresh_commits_page_while_agent_catalog_is_gated() {
    let agents_entered = Arc::new(tokio::sync::Notify::new());
    let agents_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend
        .session_page_script
        .lock()
        .expect("session page script")
        .extend([
            bp041_list(
                vec![bp041_summary("session-1", "One", 100, "agent-1")],
                true,
                Some("cursor-a"),
            ),
            bp041_list(
                vec![
                    bp041_summary("session-1", "One refreshed", 300, "agent-1"),
                    bp041_summary("session-3", "Three", 250, "agent-1"),
                ],
                false,
                Some("cursor-b"),
            ),
        ]);
    backend.session_agents_hold_call = Some(1);
    backend.session_agents_entered = Some(Arc::clone(&agents_entered));
    backend.session_agents_release = Some(Arc::clone(&agents_release));
    backend
        .session_agents_script
        .lock()
        .expect("session agents script")
        .extend([
            Ok(vec![bp041_agent("agent-1", "Agent one", true)]),
            Ok(vec![bp041_agent("agent-1", "Agent one fresh", true)]),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("initial load");
    let initial = all(&controller).session_list;
    assert_eq!(bp041_ids(&initial), ["session-1"]);
    assert_eq!(initial.rows[0].title, "One");
    let events_before = backend.session_events.lock().expect("session events").len();

    let refresh = tokio::spawn({
        let controller = controller.clone();
        async move {
            controller
                .dispatch(AppAction::LoadSessions {
                    host_id: "host-local".into(),
                })
                .await
        }
    });
    agents_entered.notified().await;
    bp041_wait_for(
        &backend,
        &controller,
        "the refresh page request to complete",
        |backend, _| backend.session_page_completed.load(Ordering::SeqCst) >= 2,
    )
    .await;
    bp041_wait_for(
        &backend,
        &controller,
        "the refreshed page to replace visible rows while the agent catalog is gated",
        |_, controller| {
            all(controller)
                .session_list
                .rows
                .iter()
                .any(|row| row.title == "One refreshed")
        },
    )
    .await;

    let gated = all(&controller).session_list;
    let events = bp041_events_since(&backend, events_before);
    let pos = |name: &str| events.iter().position(|event| event == name);
    let agents_start = pos("agents_start:1");
    let page_done = pos("page_done:1");
    let agents_done = pos("agents_done:1");
    assert!(
        agents_start.is_some() && page_done.is_some(),
        "missing call events: {events:?}"
    );
    assert_eq!(
        agents_done, None,
        "the agent catalog must still be held at the gate when rows are checked"
    );
    assert!(
        agents_start < page_done,
        "the refresh must overlap the page and agent-catalog reads; events={events:?}"
    );
    assert_eq!(
        bp041_ids(&gated),
        ["session-1", "session-3"],
        "the fresh page must replace the visible rows before the unrelated \
         agent catalog RPC settles; events={events:?}"
    );
    assert_eq!(gated.rows[0].title, "One refreshed");
    assert!(
        gated.has_more,
        "the refreshed cursor must already be committed"
    );
    assert!(!gated.complete);
    assert!(!gated.loading_more);
    assert!(gated.error.is_none());
    assert_eq!(
        gated
            .rows
            .iter()
            .map(|row| row.agent_name.as_deref())
            .collect::<Vec<_>>(),
        [Some("Agent one"), Some("Agent one")],
        "the refreshed rows initially use the already-loaded agent summaries"
    );

    agents_release.notify_one();
    refresh
        .await
        .expect("refresh task")
        .expect("refresh result");
    let settled = all(&controller).session_list;
    assert_eq!(bp041_ids(&settled), ["session-1", "session-3"]);
    assert_eq!(
        settled
            .rows
            .iter()
            .map(|row| row.title.as_str())
            .collect::<Vec<_>>(),
        ["One refreshed", "Three"]
    );
    assert_eq!(
        settled
            .rows
            .iter()
            .map(|row| row.agent_name.as_deref())
            .collect::<Vec<_>>(),
        [Some("Agent one fresh"), Some("Agent one fresh")],
        "deferred agent reconciliation updates the refreshed rows"
    );
    assert_eq!(
        settled
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["Agent one fresh"]
    );
    assert!(settled.has_more, "cursor-b survives agent reconciliation");
    assert!(!settled.complete);
    assert!(!settled.loading_more);
    assert!(settled.error.is_none());
    assert_eq!(backend.session_page_calls.load(Ordering::SeqCst), 2);
    assert_eq!(backend.session_agents_calls.load(Ordering::SeqCst), 2);
}

/// A failed agent-catalog read must never erase the catalog already projected
/// for the Host; the page itself still commits.
#[tokio::test]
async fn bp041_agent_catalog_failure_keeps_previous_agents_on_refresh_and_load_more() {
    let mut backend = BarrierBackend::new();
    backend.sessions = Some(bp041_list(
        vec![bp041_summary("session-1", "One", 100, "agent-1")],
        false,
        Some("cursor-1"),
    ));
    backend.session_more = Some(bp041_list(
        vec![bp041_summary("session-2", "Two", 90, "agent-1")],
        false,
        Some("cursor-2"),
    ));
    backend
        .session_page_script
        .lock()
        .expect("session page script")
        .extend([
            bp041_list(
                vec![bp041_summary("session-1", "One", 100, "agent-1")],
                false,
                Some("cursor-1"),
            ),
            bp041_list(
                vec![
                    bp041_summary("session-1", "One refreshed", 200, "agent-1"),
                    bp041_summary("session-3", "Three", 150, "agent-1"),
                ],
                false,
                Some("cursor-refresh"),
            ),
        ]);
    backend
        .session_agents_script
        .lock()
        .expect("session agents script")
        .extend([
            Ok(vec![bp041_agent("agent-1", "Agent one", true)]),
            Err(crate::api::CoreError::Timeout),
            Err(crate::api::CoreError::HostOffline),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("initial load");
    assert_eq!(all(&controller).session_list.agents[0].name, "Agent one");

    // Refresh: the page is scripted for the second call, then the catalog read
    // fails; the previous catalog and the fresh page both survive.
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("refresh with failed agent read");
    let refreshed = all(&controller).session_list;
    assert_eq!(bp041_ids(&refreshed), ["session-1", "session-3"]);
    assert_eq!(refreshed.rows[0].title, "One refreshed");
    assert_eq!(
        refreshed
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["Agent one"],
        "a failed agent read keeps the previous catalog"
    );
    assert_eq!(
        refreshed.rows[0].agent_name.as_deref(),
        Some("Agent one"),
        "rows keep using the previous catalog"
    );
    assert!(refreshed.error.is_none());
    assert!(refreshed.has_more);

    // Load-more: the catalog read fails again; the appended page is committed
    // and the previous catalog remains.
    controller
        .dispatch(AppAction::LoadMoreSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("load-more with failed agent read");
    let more = all(&controller).session_list;
    assert_eq!(bp041_ids(&more), ["session-1", "session-3", "session-2"]);
    assert_eq!(
        more.agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["Agent one"]
    );
    assert!(more.error.is_none());
    assert!(more.has_more);
    assert!(!more.loading_more);
}

/// Once a newer load/filter replaces the list, a late agent-catalog reply from
/// the superseded load must not overwrite the newer catalog or rows.
#[tokio::test]
async fn bp041_stale_agent_catalog_cannot_overwrite_newer_refresh() {
    let agents_entered = Arc::new(tokio::sync::Notify::new());
    let agents_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.session_more = Some(bp041_list(
        vec![bp041_summary("session-2", "Two", 90, "agent-1")],
        false,
        Some("cursor-2"),
    ));
    backend
        .session_page_script
        .lock()
        .expect("session page script")
        .extend([
            bp041_list(
                vec![bp041_summary("session-1", "One", 100, "agent-1")],
                false,
                Some("cursor-1"),
            ),
            bp041_list(
                vec![bp041_summary("session-2", "Two", 90, "agent-1")],
                false,
                Some("cursor-2"),
            ),
            bp041_list(
                vec![bp041_summary("session-1", "One newer", 400, "agent-1")],
                true,
                None,
            ),
        ]);
    backend.session_agents_hold_call = Some(1);
    backend.session_agents_entered = Some(Arc::clone(&agents_entered));
    backend.session_agents_release = Some(Arc::clone(&agents_release));
    backend
        .session_agents_script
        .lock()
        .expect("session agents script")
        .extend([
            Ok(vec![bp041_agent("agent-1", "Agent one", true)]),
            Ok(vec![bp041_agent("agent-1", "Stale catalog", true)]),
            Ok(vec![bp041_agent("agent-1", "New catalog", true)]),
        ]);
    let backend = Arc::new(backend);
    let controller = AppController::new(backend.clone());
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("initial load");
    assert_eq!(backend.session_agents_calls.load(Ordering::SeqCst), 1);

    let load_more = tokio::spawn({
        let controller = controller.clone();
        async move {
            controller
                .dispatch(AppAction::LoadMoreSessions {
                    host_id: "host-local".into(),
                })
                .await
        }
    });
    agents_entered.notified().await;
    bp041_wait_for(
        &backend,
        &controller,
        "the stale load-more page to be committed before its gated catalog returns",
        |backend, controller| {
            backend.session_page_completed.load(Ordering::SeqCst) >= 2
                && all(controller)
                    .session_list
                    .rows
                    .iter()
                    .any(|row| row.session_id == "session-2")
        },
    )
    .await;

    // A newer refresh supersedes the load-more while the old catalog read is
    // still pending; its own catalog read answers immediately.
    controller
        .dispatch(AppAction::LoadSessions {
            host_id: "host-local".into(),
        })
        .await
        .expect("newer refresh");
    let newer = all(&controller).session_list;
    assert_eq!(bp041_ids(&newer), ["session-1"]);
    assert_eq!(newer.rows[0].title, "One newer");
    assert_eq!(
        newer
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["New catalog"]
    );

    agents_release.notify_one();
    load_more
        .await
        .expect("stale load-more task")
        .expect("stale load-more result");
    let settled = all(&controller).session_list;
    assert_eq!(
        bp041_ids(&settled),
        ["session-1"],
        "the superseded load-more page must not be appended over the newer refresh"
    );
    assert_eq!(settled.rows[0].title, "One newer");
    assert_eq!(
        settled.rows[0].agent_name.as_deref(),
        Some("New catalog"),
        "the stale catalog reply must not overwrite the newer row metadata"
    );
    assert_eq!(
        settled
            .agents
            .iter()
            .map(|a| a.name.as_str())
            .collect::<Vec<_>>(),
        ["New catalog"],
        "the stale catalog reply must not overwrite the newer agent catalog"
    );
    assert!(settled.complete);
    assert!(!settled.has_more);
    assert!(!settled.loading_more);
    assert!(settled.error.is_none());
}

// -- Deep Scout 3 batch: Core app-state fixes (BP-130..BP-134) ---------------

// a session-targeted `SaveDraft` is durable even when the session is
// not the currently open conversation (fire-and-forget flush on switch/close,
// failed-send recovery for an old route).

#[tokio::test]
async fn bp130_save_draft_after_close_persists_and_reloads() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-a");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open A");
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close A");

    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "typed in A".to_owned(),
        })
        .await
        .expect("a post-close draft flush is still acknowledged");
    assert_eq!(
        controller
            .read_draft(&session)
            .await
            .expect("read persisted draft"),
        Some("typed in A".to_owned()),
        "SaveDraft after CloseConversation must persist the typed text instead of silently dropping it"
    );
    assert_eq!(
        persisted_document(&backend, &session)
            .await
            .map(|document| document.text),
        Some("typed in A".to_owned()),
        "the backend draft document must carry the supplied text"
    );

    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen A");
    controller
        .dispatch(AppAction::LoadDraft {
            session: session.clone(),
        })
        .await
        .expect("load persisted draft");
    assert_eq!(
        conversation(&controller).draft.as_deref(),
        Some("typed in A"),
        "reopening A restores the text that was typed before it closed"
    );
}

#[tokio::test]
async fn bp130_save_draft_for_non_current_session_persists_with_disk_chips() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("keep.bin");
    std::fs::write(&photo, b"keep-bytes").expect("write staged file");
    // A earlier process persisted A's draft with an attachment and older text.
    let seeded = crate::app_state::backend::DraftDocument {
        text: "earlier".to_owned(),
        local_uploads: vec![local_upload(&photo, "keep.bin")],
        remote_refs: Vec::new(),
    };
    backend
        .save_draft_document(&session_a.key(), &seeded)
        .await
        .expect("seed persisted document");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to B");
    let draft_b_before = conversation(&controller).draft.clone();

    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "updated text".to_owned(),
        })
        .await
        .expect("save A while B is open");
    assert_eq!(
        controller
            .read_draft(&session_a)
            .await
            .expect("read persisted draft"),
        Some("updated text".to_owned()),
        "a SaveDraft for a non-current session must persist the supplied text"
    );
    let persisted = persisted_document(&backend, &session_a)
        .await
        .expect("persisted document");
    assert_eq!(persisted.text, "updated text");
    let names: Vec<&str> = persisted
        .local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["keep.bin"],
        "a non-current save must keep the attachment metadata already on disk"
    );
    assert_eq!(
        conversation(&controller).draft,
        draft_b_before,
        "saving A's background draft must not rewrite B's open composer"
    );

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("reopen A");
    controller
        .dispatch(AppAction::LoadDraft {
            session: session_a.clone(),
        })
        .await
        .expect("load A draft");
    let reopened = conversation(&controller);
    assert_eq!(reopened.draft.as_deref(), Some("updated text"));
    let restored: Vec<&str> = reopened
        .draft_local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        restored,
        ["keep.bin"],
        "reopening A restores the updated text together with its persisted chip"
    );
}

#[tokio::test]
async fn bp130_save_draft_after_switch_preserves_staged_chip_metadata() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("keep.bin");
    std::fs::write(&photo, b"keep-bytes").expect("write staged file");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "keep.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 10,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage chip on A");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "first".to_owned(),
        })
        .await
        .expect("save first text");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to B");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "updated text".to_owned(),
        })
        .await
        .expect("save A from B");

    let persisted = persisted_document(&backend, &session_a)
        .await
        .expect("persisted document");
    assert_eq!(
        persisted.text, "updated text",
        "the non-current save must update the text A had while it was open"
    );
    let names: Vec<&str> = persisted
        .local_uploads
        .iter()
        .map(|upload| upload.name.as_str())
        .collect();
    assert_eq!(
        names,
        ["keep.bin"],
        "the chip staged while A was open must stay in A's persisted document"
    );
}

#[tokio::test]
async fn bp130_racing_switch_keeps_newer_non_current_save_over_older_in_flight_write() {
    let (backend, entered, release) = gated_draft_backend(0);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    let older = {
        let controller = Arc::clone(&controller);
        let session = session_a.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "older typed".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    // The user switches away while A's older write is still in flight, then
    // A's newest text (for example a failed-send recovery) is saved.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to B");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "newer typed".to_owned(),
        })
        .await
        .expect("newer save completes while the older write is gated");
    assert_eq!(
        persisted_document(&backend, &session_a)
            .await
            .map(|document| document.text),
        Some("newer typed".to_owned()),
        "the newer non-current save must be persisted while the older write is still gated"
    );

    release.notify_one();
    older
        .await
        .expect("join older save")
        .expect("older save ok");
    assert_eq!(
        persisted_document(&backend, &session_a)
            .await
            .map(|document| document.text),
        Some("newer typed".to_owned()),
        "the older gated write must not roll back the newer text after it settles"
    );
    assert_eq!(
        conversation(&controller).draft,
        None,
        "saving A's draft must not leak into B's composer"
    );
}

#[tokio::test]
async fn bp130_racing_close_keeps_newer_non_current_save_over_older_in_flight_write() {
    let (backend, entered, release) = gated_draft_backend(0);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    let older = {
        let controller = Arc::clone(&controller);
        let session = session_a.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SaveDraft {
                    session,
                    text: "older typed".to_owned(),
                })
                .await
        })
    };
    entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close A");
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "newer typed".to_owned(),
        })
        .await
        .expect("newer save after close");
    assert_eq!(
        persisted_document(&backend, &session_a)
            .await
            .map(|document| document.text),
        Some("newer typed".to_owned()),
        "a save that lands after close must not be dropped behind the older in-flight write"
    );
    release.notify_one();
    older
        .await
        .expect("join older save")
        .expect("older save ok");
    assert_eq!(
        persisted_document(&backend, &session_a)
            .await
            .map(|document| document.text),
        Some("newer typed".to_owned()),
        "the older gated write must settle to the newest draft text"
    );
}

#[tokio::test]
async fn bp130_non_current_save_and_clear_keep_latest_intent_order() {
    let backend = Arc::new(BarrierBackend::new());
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    let session_c = SessionRef::new("host", "session-c");
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("keep.bin");
    std::fs::write(&photo, b"keep-bytes").expect("write staged file");

    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "keep.bin".to_owned(),
            media_type: "application/octet-stream".to_owned(),
            size_bytes: 10,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::File,
        })
        .await
        .expect("stage chip on A");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to B");

    // Save after switch persists the new text with the chip metadata.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "typed after switch".to_owned(),
        })
        .await
        .expect("save A");
    let saved = persisted_document(&backend, &session_a)
        .await
        .expect("persisted document");
    assert_eq!(
        saved.text, "typed after switch",
        "a swap of the old route's draft must keep the typed text"
    );
    assert_eq!(saved.local_uploads.len(), 1, "chip metadata is preserved");

    // A newer ClearDraft after close clears only the text, keeping the chip.
    controller
        .dispatch(AppAction::ClearDraft {
            session: session_a.clone(),
        })
        .await
        .expect("clear A after close");
    let cleared = persisted_document(&backend, &session_a)
        .await
        .expect("cleared-text document keeps the chip");
    assert_eq!(
        cleared.text, "",
        "ClearDraft must remain the newest intent after a non-current SaveDraft"
    );
    assert_eq!(
        cleared.local_uploads.len(),
        1,
        "a post-close ClearDraft still preserves persisted attachments"
    );

    // Typing again after the non-current clear restores text on top of the chip.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_a.clone(),
            text: "typed again".to_owned(),
        })
        .await
        .expect("save A after clear");
    let restored = persisted_document(&backend, &session_a)
        .await
        .expect("persisted document");
    assert_eq!(restored.text, "typed again");
    assert_eq!(restored.local_uploads.len(), 1);

    // Save then clear for a session with no attachments ends fully cleared.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session_c.clone(),
            text: "orphan text".to_owned(),
        })
        .await
        .expect("save C");
    assert_eq!(
        controller
            .read_draft(&session_c)
            .await
            .expect("read C draft"),
        Some("orphan text".to_owned()),
        "a non-current SaveDraft for an untouched session persists"
    );
    controller
        .dispatch(AppAction::ClearDraft {
            session: session_c.clone(),
        })
        .await
        .expect("clear C");
    assert_eq!(
        persisted_document(&backend, &session_c).await,
        None,
        "a newer ClearDraft must win over the older non-current save"
    );
    assert_eq!(
        controller
            .read_draft(&session_c)
            .await
            .expect("read C draft after clear"),
        None
    );
}

// an in-flight `@` capability probe must not resurrect a dismissed
// popup or roll back a committed mention / cleared draft.

fn bp131_remote_file_item() -> crate::app_state::snapshot::AppCompletionItem {
    crate::app_state::snapshot::AppCompletionItem {
        id: "/work/src/lib.rs".to_owned(),
        title: "lib.rs".to_owned(),
        subtitle: "src/lib.rs".to_owned(),
        trigger_name: String::new(),
        kind: crate::app_state::snapshot::AppCompletionItemKind::RemoteFile,
        instant: false,
        path: Some("/work/src/lib.rs".to_owned()),
    }
}

fn bp131_gated_caps() -> (
    Arc<BarrierBackend>,
    Arc<tokio::sync::Notify>,
    Arc<tokio::sync::Notify>,
) {
    let mut backend = BarrierBackend::new();
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    backend.caps_entered = Some(Arc::clone(&entered));
    backend.caps_release = Some(Arc::clone(&release));
    (Arc::new(backend), entered, release)
}

#[tokio::test]
async fn bp131_dismissing_at_popup_during_capability_probe_does_not_reopen_it() {
    let (backend, entered, release) = bp131_gated_caps();
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));
    let caps_wait = entered.notified();
    tokio::pin!(caps_wait);
    let update = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@sr".to_owned(),
                    cursor_utf16: 3,
                })
                .await
        })
    };
    caps_wait.as_mut().await;
    let probing = conversation(&controller);
    assert_eq!(probing.draft.as_deref(), Some("@sr"));
    assert_eq!(
        probing.completion.as_ref().map(|c| c.query.as_str()),
        Some("sr"),
        "the `@` popup is open while the capability read is in flight"
    );

    controller
        .dispatch(AppAction::DismissComposerCompletion)
        .await
        .expect("dismiss");
    assert!(conversation(&controller).completion.is_none());

    release.notify_waiters();
    update.await.expect("join update").expect("update ok");
    let settled = conversation(&controller);
    assert_eq!(settled.draft.as_deref(), Some("@sr"));
    assert!(
        settled.completion.is_none(),
        "a late capability answer must not reopen a popup the user dismissed"
    );
}

#[tokio::test]
async fn bp131_commit_during_capability_probe_keeps_the_committed_mention() {
    let (backend, entered, release) = bp131_gated_caps();
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));
    // Seed the short-lived `@` cache with a row matching `sr`, like the second
    // `@` search after a first search populated it.
    controller
        .shared
        .at_completion_cache
        .lock()
        .expect("at completion cache")
        .insert(
            ("host-local".to_owned(), String::new()),
            CachedAtCompletion {
                items: vec![bp131_remote_file_item()],
                fetched_at: std::time::Instant::now(),
            },
        );
    let caps_wait = entered.notified();
    tokio::pin!(caps_wait);
    let update = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@sr".to_owned(),
                    cursor_utf16: 3,
                })
                .await
        })
    };
    caps_wait.as_mut().await;
    let probing = conversation(&controller);
    let completion = probing.completion.expect("popup with the seeded row");
    assert_eq!(completion.query, "sr");
    assert_eq!(
        completion
            .items
            .iter()
            .map(|i| i.id.as_str())
            .collect::<Vec<_>>(),
        ["/work/src/lib.rs"],
        "the seeded item is displayed while the capability probe is in flight"
    );

    controller
        .dispatch(AppAction::ApplyComposerCompletion {
            item_id: "/work/src/lib.rs".to_owned(),
        })
        .await
        .expect("commit the seeded mention");
    let committed = conversation(&controller);
    assert_eq!(
        committed.draft.as_deref(),
        Some("@src/lib.rs "),
        "the mention commit replaces the @query token"
    );
    assert!(committed.completion.is_none());

    release.notify_waiters();
    update.await.expect("join update").expect("update ok");
    let settled = conversation(&controller);
    assert_eq!(
        settled.draft.as_deref(),
        Some("@src/lib.rs "),
        "the late capability probe must not roll the committed mention back to @sr"
    );
    assert!(
        settled.completion.is_none(),
        "the popup must not reopen after the mention was committed"
    );
    assert_eq!(
        persisted_document(&backend, &session)
            .await
            .map(|document| document.text),
        Some("@src/lib.rs ".to_owned()),
        "in-memory and persisted composer text stay on the committed mention"
    );
}

#[tokio::test]
async fn bp131_clear_draft_during_capability_probe_is_not_overwritten() {
    let (backend, entered, release) = bp131_gated_caps();
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));
    let caps_wait = entered.notified();
    tokio::pin!(caps_wait);
    let update = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@sr".to_owned(),
                    cursor_utf16: 3,
                })
                .await
        })
    };
    caps_wait.as_mut().await;
    assert_eq!(
        conversation(&controller)
            .completion
            .as_ref()
            .map(|c| c.query.as_str()),
        Some("sr")
    );

    controller
        .dispatch(AppAction::ClearDraft {
            session: session.clone(),
        })
        .await
        .expect("clear the draft");
    assert!(conversation(&controller).draft.is_none());

    release.notify_waiters();
    update.await.expect("join update").expect("update ok");
    let settled = conversation(&controller);
    assert!(
        settled.draft.is_none(),
        "a late capability probe must not restore a draft the user cleared"
    );
    assert!(
        settled.completion.is_none(),
        "a cleared draft has no popup to refresh, and a late probe must not reopen one"
    );
    assert_eq!(persisted_document(&backend, &session).await, None);
}

#[tokio::test]
async fn bp131_capability_answer_still_refreshes_an_open_at_popup() {
    let (backend, entered, release) = bp131_gated_caps();
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));
    let caps_wait = entered.notified();
    tokio::pin!(caps_wait);
    let update = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor {
                    text: "@sr".to_owned(),
                    cursor_utf16: 3,
                })
                .await
        })
    };
    caps_wait.as_mut().await;
    assert_eq!(
        conversation(&controller)
            .completion
            .expect("loading popup")
            .status,
        crate::app_state::snapshot::AppCompletionStatus::Loading
    );
    release.notify_waiters();
    update.await.expect("join update").expect("update ok");
    let settled = conversation(&controller);
    assert_eq!(settled.draft.as_deref(), Some("@sr"));
    let completion = settled.completion.expect("popup stays open");
    assert_eq!(completion.query, "sr");
    assert_eq!(
        completion.status,
        crate::app_state::snapshot::AppCompletionStatus::Ready,
        "a normal capability answer still settles the open popup's status"
    );
    assert!(!completion.can_browse_host);
}

// an ambiguous queue mutation keeps an uncertain banner, reconciles
// against Host truth with one bounded read, and still reports the error.

fn bp132_command_handle(status: crate::api::OnlineStatus) -> crate::api::CommandHandle {
    crate::api::CommandHandle {
        request_id: "req-queue".to_owned(),
        command_id: "cmd-queue".to_owned(),
        status,
        message_id: None,
        delivery_id: None,
        model_selection: None,
        lifecycle_receipt: None,
        question_receipt: None,
    }
}

fn bp132_apply_host_queue_mutation(
    queue: &mut crate::api::PendingQueue,
    item_id: &str,
    action: crate::api::PendingQueueAction,
    text: &str,
) {
    match action {
        crate::api::PendingQueueAction::Remove => {
            queue.items.retain(|item| item.item_id != item_id);
        }
        crate::api::PendingQueueAction::Edit => {
            if let Some(item) = queue.items.iter_mut().find(|item| item.item_id == item_id) {
                item.blocks = vec![crate::api::PendingQueueBlock::Text {
                    text: text.to_owned(),
                }];
            }
        }
        crate::api::PendingQueueAction::Promote => {
            if let Some(index) = queue.items.iter().position(|item| item.item_id == item_id) {
                let item = queue.items.remove(index);
                queue.items.insert(0, item);
            }
        }
    }
}

fn bp132_queue_ids(controller: &AppController) -> Vec<String> {
    conversation(controller)
        .queue
        .expect("queue")
        .items
        .iter()
        .map(|item| item.item_id.clone())
        .collect()
}

fn bp132_queue_texts(controller: &AppController) -> Vec<String> {
    conversation(controller)
        .queue
        .expect("queue")
        .items
        .iter()
        .map(|item| item.text.clone())
        .collect()
}

fn bp132_backend(
    host_queue: &[&str],
    outcome: crate::api::CoreResult<crate::api::CommandHandle>,
) -> Arc<BarrierBackend> {
    let mut backend = BarrierBackend::new();
    backend.host_queue = Some(Arc::new(std::sync::Mutex::new(queue_with_items(
        host_queue,
    ))));
    backend.queue_mutate_applies = true;
    backend
        .queue_mutate_results
        .lock()
        .expect("queue mutate results")
        .push_back(outcome);
    Arc::new(backend)
}

#[tokio::test]
async fn bp132_uncertain_queue_remove_reconciles_with_host_truth() {
    for (label, outcome, expected_code) in [
        (
            "unknown handle",
            Ok(bp132_command_handle(crate::api::OnlineStatus::Unknown)),
            ErrorCode::UnknownResult,
        ),
        (
            "timeout error",
            Err(crate::api::CoreError::Timeout),
            ErrorCode::Timeout,
        ),
    ] {
        let backend = bp132_backend(&["remove-me", "keep-me"], outcome);
        let controller = Arc::new(AppController::new(
            Arc::clone(&backend) as Arc<dyn CoreBackend>
        ));
        let session = SessionRef::new("host", "session-1");
        controller
            .dispatch(AppAction::OpenConversation {
                session: session.clone(),
            })
            .await
            .expect("open");
        controller
            .dispatch(AppAction::RefreshQueue)
            .await
            .expect("load queue");
        assert_eq!(
            bp132_queue_ids(&controller),
            ["item-remove-me", "item-keep-me"]
        );

        let error = controller
            .dispatch(AppAction::QueueAction {
                item_id: "item-remove-me".to_owned(),
                action: QueueItemAction::Remove,
                text: None,
            })
            .await
            .expect_err("an ambiguous removal must still report that its outcome is unknown");
        assert_eq!(error.code, expected_code, "{label}: returned error");
        assert_eq!(
            backend
                .queue_calls
                .load(std::sync::atomic::Ordering::SeqCst),
            2,
            "{label}: an ambiguous mutation must issue one reconcile load_queue read"
        );
        let settled = conversation(&controller);
        assert_eq!(
            settled.command.status,
            crate::app_state::snapshot::AppCommandStatus::Uncertain,
            "{label}: the banner must stay uncertain instead of claiming a refusal"
        );
        assert!(
            settled.command.error.is_some(),
            "{label}: the uncertain banner keeps the failed command error"
        );
        assert_eq!(
            bp132_queue_ids(&controller),
            ["item-keep-me"],
            "{label}: the reconciled queue must match Host truth after the Host applied the removal"
        );
    }
}

#[tokio::test]
async fn bp132_uncertain_queue_promote_reconciles_with_host_truth() {
    let backend = bp132_backend(&["a", "b", "c"], Err(crate::api::CoreError::Timeout));
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");
    assert_eq!(bp132_queue_ids(&controller), ["item-a", "item-b", "item-c"]);

    let error = controller
        .dispatch(AppAction::QueueAction {
            item_id: "item-c".to_owned(),
            action: QueueItemAction::Promote,
            text: None,
        })
        .await
        .expect_err("an ambiguous promote must still report that its outcome is unknown");
    assert_eq!(error.code, ErrorCode::Timeout);
    assert_eq!(
        backend
            .queue_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "an ambiguous promote must issue one reconcile load_queue read"
    );
    let settled = conversation(&controller);
    assert_eq!(
        settled.command.status,
        crate::app_state::snapshot::AppCommandStatus::Uncertain
    );
    assert_eq!(
        bp132_queue_ids(&controller),
        ["item-c", "item-a", "item-b"],
        "the reconciled queue must show the Host's promoted order, not the rolled-back order"
    );
}

#[tokio::test]
async fn bp132_uncertain_queue_edit_reconciles_with_host_truth() {
    let backend = bp132_backend(
        &["alpha", "beta"],
        Ok(bp132_command_handle(crate::api::OnlineStatus::Unknown)),
    );
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");
    assert_eq!(bp132_queue_texts(&controller), ["alpha", "beta"]);

    let error = controller
        .dispatch(AppAction::QueueAction {
            item_id: "item-beta".to_owned(),
            action: QueueItemAction::Edit,
            text: Some("BETA edited".to_owned()),
        })
        .await
        .expect_err("an ambiguous edit must still report that its outcome is unknown");
    assert_eq!(error.code, ErrorCode::UnknownResult);
    assert_eq!(
        backend
            .queue_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "an ambiguous edit must issue one reconcile load_queue read"
    );
    let settled = conversation(&controller);
    assert_eq!(
        settled.command.status,
        crate::app_state::snapshot::AppCommandStatus::Uncertain
    );
    assert_eq!(
        bp132_queue_texts(&controller),
        ["alpha", "BETA edited"],
        "the reconciled queue must show the Host's edited text, not the rolled-back text"
    );
}

#[tokio::test]
async fn bp132_definite_rejected_queue_mutation_still_rolls_back_without_reconcile_read() {
    let mut backend = BarrierBackend::new();
    backend.host_queue = Some(Arc::new(std::sync::Mutex::new(queue_with_items(&[
        "remove-me",
        "keep-me",
    ]))));
    // The Host refuses the mutation without applying it.
    backend.queue_mutate_applies = false;
    backend
        .queue_mutate_results
        .lock()
        .expect("queue mutate results")
        .push_back(Ok(bp132_command_handle(crate::api::OnlineStatus::Rejected)));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host", "session-1");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load queue");

    let error = controller
        .dispatch(AppAction::QueueAction {
            item_id: "item-remove-me".to_owned(),
            action: QueueItemAction::Remove,
            text: None,
        })
        .await
        .expect_err("a definite rejection must report failure");
    assert_eq!(error.code, ErrorCode::HostRejected);
    assert_eq!(
        backend
            .queue_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "a definite refusal is newer information; it must not issue a reconcile read"
    );
    let settled = conversation(&controller);
    assert_eq!(
        settled.command.status,
        crate::app_state::snapshot::AppCommandStatus::Rejected,
        "a definite refusal keeps the rejected banner"
    );
    assert_eq!(
        bp132_queue_ids(&controller),
        ["item-remove-me", "item-keep-me"],
        "a definite refusal restores the refused row as before"
    );
}

#[tokio::test]
async fn bp132_stale_ambiguous_reconcile_read_cannot_overwrite_a_newer_conversation() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.host_queue = Some(Arc::new(std::sync::Mutex::new(queue_with_items(&[
        "remove-me",
        "keep-me",
    ]))));
    backend.queue_mutate_applies = true;
    backend
        .queue_mutate_results
        .lock()
        .expect("queue mutate results")
        .push_back(Ok(bp132_command_handle(crate::api::OnlineStatus::Unknown)));
    // Hold the reconcile read (load call #1), not the initial refresh (#0).
    backend.queue_hold_call = Some(1);
    backend.queue_entered = Some(Arc::clone(&entered));
    backend.queue_release = Some(Arc::clone(&release));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session_a = SessionRef::new("host", "session-a");
    let session_b = SessionRef::new("host", "session-b");
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_a.clone(),
        })
        .await
        .expect("open A");
    controller
        .dispatch(AppAction::RefreshQueue)
        .await
        .expect("load A queue");

    let reconcile_wait = entered.notified();
    tokio::pin!(reconcile_wait);
    let action = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::QueueAction {
                    item_id: "item-remove-me".to_owned(),
                    action: QueueItemAction::Remove,
                    text: None,
                })
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), reconcile_wait.as_mut())
        .await
        .expect("an ambiguous mutation must start its reconcile read");

    // The user switches to B while A's reconcile read is still in flight.
    controller
        .dispatch(AppAction::OpenConversation {
            session: session_b.clone(),
        })
        .await
        .expect("switch to B");
    assert!(conversation(&controller).queue.is_none());
    release.notify_one();
    let error = action
        .await
        .expect("join queue action")
        .expect_err("ambiguous removal still reports uncertainty");
    assert_eq!(error.code, ErrorCode::UnknownResult);
    let settled = conversation(&controller);
    assert_eq!(
        settled.session,
        Some(session_b.clone()),
        "the newer conversation stays open"
    );
    assert!(
        settled.queue.is_none(),
        "A's late reconcile read must not project A's Host queue into B"
    );
    assert_eq!(
        backend
            .queue_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2
    );
}

// a stale in-flight page must not drop a locally created/forked row.

#[tokio::test]
async fn bp134_stale_session_list_page_keeps_a_created_row_and_its_workspace() {
    let mut backend = BarrierBackend::new();
    let page_wait = Arc::new(tokio::sync::Notify::new());
    let page_release = Arc::new(tokio::sync::Notify::new());
    backend.sessions_entered = Some(Arc::clone(&page_wait));
    backend.sessions_release = Some(Arc::clone(&page_release));
    let mut stale_page = cached_page("old-session", "/work/old");
    stale_page.workspaces = vec![crate::api::WorkspaceSummary {
        cwd: "/work/old".to_owned(),
        name: "old".to_owned(),
        instance_id: "agent".to_owned(),
        session_count: 1,
        active_count: 0,
        latest_updated_at_unix_ms: 2,
    }];
    backend.sessions = Some(stale_page);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));

    let load_wait = page_wait.notified();
    tokio::pin!(load_wait);
    let load = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessions {
                    host_id: "host-a".to_owned(),
                })
                .await
        })
    };
    load_wait.as_mut().await;

    let create = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::CreateSession {
                    host_id: "host-a".to_owned(),
                    request: crate::app_state::snapshot::SessionCreateRequest {
                        cwd: Some("/work/new".to_owned()),
                        ..Default::default()
                    },
                })
                .await
        })
    };
    backend.create_entered.notified().await;
    backend.create_release.notify_one();
    create.await.expect("join create").expect("create ok");
    let created = all(&controller).session_list;
    assert_eq!(
        bp041_ids(&created),
        ["created-on-host-a"],
        "the confirmed create is inserted locally before the stale page lands"
    );

    // The page started before the create now returns without the new session.
    page_release.notify_one();
    load.await.expect("join load").expect("load ok");
    let settled = all(&controller).session_list;
    assert_eq!(
        bp041_ids(&settled),
        ["created-on-host-a", "old-session"],
        "the stale page must not drop the locally created row"
    );
    let new_workspace = settled
        .workspaces
        .iter()
        .find(|workspace| workspace.cwd == "/work/new")
        .expect("the created row's workspace is projected in the local summaries");
    assert_eq!(new_workspace.session_count, 1);
    let old_workspace = settled
        .workspaces
        .iter()
        .find(|workspace| workspace.cwd == "/work/old")
        .expect("the page's existing workspace remains");
    assert_eq!(old_workspace.session_count, 1);
}

#[tokio::test]
async fn bp134_stale_session_list_page_keeps_a_forked_child_row_and_workspace_count() {
    let mut backend = BarrierBackend::new();
    let page_wait = Arc::new(tokio::sync::Notify::new());
    let page_release = Arc::new(tokio::sync::Notify::new());
    backend.sessions_entered = Some(Arc::clone(&page_wait));
    backend.sessions_release = Some(Arc::clone(&page_release));
    let mut stale_page = cached_page("parent-session", "/work/parent");
    stale_page.workspaces = vec![crate::api::WorkspaceSummary {
        cwd: "/work/parent".to_owned(),
        name: "parent".to_owned(),
        instance_id: "agent".to_owned(),
        session_count: 1,
        active_count: 0,
        latest_updated_at_unix_ms: 2,
    }];
    backend.sessions = Some(stale_page);
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));

    // First load establishes the parent row and workspace catalog.
    let first_wait = page_wait.notified();
    tokio::pin!(first_wait);
    let first = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessions {
                    host_id: "host-a".to_owned(),
                })
                .await
        })
    };
    first_wait.as_mut().await;
    page_release.notify_one();
    first
        .await
        .expect("join first load")
        .expect("first load ok");
    assert_eq!(
        bp041_ids(&all(&controller).session_list),
        ["parent-session"]
    );

    // A refresh starts, then the user forks while its page is still in flight.
    let refresh_wait = page_wait.notified();
    tokio::pin!(refresh_wait);
    let refresh = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::LoadSessions {
                    host_id: "host-a".to_owned(),
                })
                .await
        })
    };
    refresh_wait.as_mut().await;
    let fork = {
        let controller = Arc::clone(&controller);
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::ForkSessionAt {
                    session: SessionRef::new("host-a", "parent-session"),
                })
                .await
        })
    };
    backend.fork_entered.notified().await;
    backend.fork_release.notify_one();
    fork.await.expect("join fork").expect("fork ok");
    assert_eq!(
        bp041_ids(&all(&controller).session_list),
        ["child-of-parent-session", "parent-session"],
        "the confirmed fork child is inserted locally before the stale page lands"
    );

    page_release.notify_one();
    refresh.await.expect("join refresh").expect("refresh ok");
    let settled = all(&controller).session_list;
    assert_eq!(
        bp041_ids(&settled),
        ["child-of-parent-session", "parent-session"],
        "the stale page must not drop the locally inserted fork child"
    );
    let workspace = settled
        .workspaces
        .iter()
        .find(|workspace| workspace.cwd == "/work/parent")
        .expect("parent workspace");
    assert_eq!(
        workspace.session_count, 2,
        "the local fork child's workspace count is folded into the stale page's catalog"
    );
}

#[tokio::test]
async fn bug29_resend_message_reuses_exact_item_id_for_image_only_and_trimmed_text() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo_a = dir.path().join("a.jpg");
    let photo_b = dir.path().join("b.jpg");
    std::fs::write(&photo_a, b"jpeg-a").expect("write a.jpg");
    std::fs::write(&photo_b, b"jpeg-b").expect("write b.jpg");

    let backend = Arc::new(BarrierBackend::new());
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);
    let session = SessionRef::new("host-local", "session-idle");

    let make_failed_entry =
        |client_id: &str, seq: u64, text: &str, photo: Option<(&std::path::Path, &str)>| {
            let local_uploads = photo
                .map(|(path, name)| {
                    vec![crate::app_state::snapshot::AppDraftLocalUpload {
                        id: format!("u-{seq}"),
                        name: name.to_owned(),
                        media_type: "image/jpeg".to_owned(),
                        size_bytes: 6,
                        kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
                        staging_path: path.to_string_lossy().to_string(),
                        thumbnail_path: None,
                        upload_state: crate::app_state::snapshot::AppDraftUploadState::Staged,
                        error: None,
                    }]
                })
                .unwrap_or_default();
            crate::app_state::stores::outbox::OutboxEntry {
                client_id: client_id.to_owned(),
                sequence: seq,
                operation_id: format!("op-{seq:032x}"),
                session: session.clone(),
                text: text.to_owned(),
                delivery: AppDeliveryChoice::Send,
                attachments: crate::app_state::backend::SendAttachments {
                    local_uploads,
                    remote_refs: Vec::new(),
                },
                created_at_unix_ms: 1_000 + seq as i64,
                state: crate::app_state::stores::outbox::OutboxState::Failed {
                    error: AppError::new(ErrorCode::HostRejected),
                },
                interrupt_after_send: false,
                stop_dispatched: false,
                queued_behind_turn: false,
                accepted_pending_host_sync: false,
                baseline_user_ids: None,
                baseline_complete: false,
            }
        };

    controller.update_state(|state| {
        state.outbox.upsert(make_failed_entry(
            "local-1",
            1,
            "",
            Some((&photo_a, "a.jpg")),
        ));
        state.outbox.upsert(make_failed_entry(
            "local-2",
            2,
            "",
            Some((&photo_b, "b.jpg")),
        ));
        state
            .outbox
            .upsert(make_failed_entry("local-3", 3, "  hello  ", None));
        state
            .outbox
            .upsert(make_failed_entry("local-4", 4, "hello", None));
    });
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("open conversation with hydrated failed outbox entries");

    // Resend local-1 specifically; while in flight, local-1 must be Pending with a.jpg
    // and local-2 must remain Failed with b.jpg.
    let resend = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::ResendMessage {
                    text: String::new(),
                    item_id: Some("local-1".to_owned()),
                })
                .await
        })
    };
    backend.send_entered.notified().await;

    let snap = conversation(&controller);
    let item1 = snap
        .timeline
        .iter()
        .find(|item| item.item_id == "local-1")
        .expect("local-1 must still exist");
    let item2 = snap
        .timeline
        .iter()
        .find(|item| item.item_id == "local-2")
        .expect("local-2 must still exist");
    assert_eq!(
        item1.state,
        ItemState::Pending,
        "local-1 must transition to Pending on ResendMessage(item_id=local-1)"
    );
    assert!(
        item1.blocks.iter().any(|block| matches!(
            &block.payload,
            crate::app_state::snapshot::BlockPayload::Attachment { name, .. } if name == "a.jpg"
        )),
        "local-1 must keep a.jpg"
    );
    assert_eq!(
        item2.state,
        ItemState::Failed,
        "local-2 must remain Failed when resending local-1"
    );
    assert!(
        item2.blocks.iter().any(|block| matches!(
            &block.payload,
            crate::app_state::snapshot::BlockPayload::Attachment { name, .. } if name == "b.jpg"
        )),
        "local-2 must keep b.jpg and not be overwritten with a.jpg"
    );

    backend.send_release.notify_one();
    resend.await.expect("join resend").expect("resend ok");

    // Return the session to idle before Part B so ResendMessage uses idle
    // (in-place) delivery rather than queuing behind the turn started by local-1.
    controller.update_state(|state| {
        state.conversation.apply_capabilities(None, false);
    });

    // Part B: whitespace-trimmed ResendMessage text matching exact item_id (local-3 vs local-4).
    let resend_trimmed = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::ResendMessage {
                    text: "hello".to_owned(),
                    item_id: Some("local-3".to_owned()),
                })
                .await
        })
    };
    backend.send_entered.notified().await;
    let snap_trimmed = conversation(&controller);
    let first_item = snap_trimmed
        .timeline
        .iter()
        .find(|item| item.item_id == "local-3")
        .expect("local-3 failed text item");
    let second_item = snap_trimmed
        .timeline
        .iter()
        .find(|item| item.item_id == "local-4")
        .expect("local-4 failed text item");
    assert_eq!(
        first_item.state,
        ItemState::Pending,
        "exact item_id must transition to Pending even when ResendMessage text is trimmed"
    );
    assert_eq!(
        second_item.state,
        ItemState::Failed,
        "sibling failed text bubble must remain Failed"
    );
    backend.send_release.notify_one();
    resend_trimmed
        .await
        .expect("join trimmed resend")
        .expect("trimmed resend ok");

    // Same-class sweep: DiscardLocalItem must NOT delete a staging file still
    // referenced by another surviving outbox entry.
    let shared_photo = dir.path().join("shared-staging.jpg");
    std::fs::write(&shared_photo, b"shared-jpeg").expect("write shared photo");
    controller.update_state(|state| {
        state.outbox.upsert(make_failed_entry(
            "local-10",
            10,
            "first",
            Some((&shared_photo, "shared-staging.jpg")),
        ));
        state.outbox.upsert(make_failed_entry(
            "local-11",
            11,
            "second",
            Some((&shared_photo, "shared-staging.jpg")),
        ));
    });
    controller
        .dispatch(AppAction::OpenConversation {
            session: session.clone(),
        })
        .await
        .expect("reopen for discard guard");
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-10".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard local-10");
    assert!(
        shared_photo.is_file(),
        "DiscardLocalItem must not delete a staging file still referenced by local-11 in outbox"
    );
    controller
        .dispatch(AppAction::DiscardLocalItem {
            item_id: "local-11".to_owned(),
            restore_to_draft: false,
        })
        .await
        .expect("discard local-11");
    assert!(
        !shared_photo.exists(),
        "DiscardLocalItem must delete the staging file once no outbox entry references it"
    );
}

#[tokio::test]
async fn bug30_switched_away_queued_resend_retires_original_failed_outbox_entry() {
    let dir = tempfile::tempdir().expect("tempdir");
    let photo = dir.path().join("queued-retry.jpg");
    std::fs::write(&photo, b"jpeg-queued-retry").expect("write photo");

    let backend = BarrierBackend::new();
    backend
        .send_failures
        .lock()
        .expect("send failures")
        .extend([SendFailure::HostRejected, SendFailure::None]);
    let backend = Arc::new(backend);
    let scenario =
        crate::app_state::scenario::scenario_by_id("conversation.idle-ready").expect("scenario");
    let controller = AppController::with_parts(
        Arc::clone(&backend) as Arc<dyn CoreBackend>,
        Arc::new(FixedClock::new(scenario.now_unix_ms)),
        Some("conversation.idle-ready".to_owned()),
    );
    controller.seed(&scenario);

    // Stage photo + fail initial send local-1.
    controller
        .dispatch(AppAction::StageLocalUpload {
            staging_path: photo.to_string_lossy().to_string(),
            name: "queued-retry.jpg".to_owned(),
            media_type: "image/jpeg".to_owned(),
            size_bytes: 17,
            kind: crate::app_state::snapshot::AppDraftLocalUploadKind::Camera,
        })
        .await
        .expect("stage photo");
    let initial_send = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::SendMessage {
                    text: "retry me".to_owned(),
                    delivery: AppDeliveryChoice::Send,
                })
                .await
        })
    };
    backend.send_entered.notified().await;
    backend.send_release.notify_one();
    assert!(initial_send.await.expect("join").is_err());
    assert!(
        session_row(&controller, "session-idle").has_failed_send,
        "failed send must set has_failed_send"
    );

    // Mark session running with ENQUEUE_AFTER_RUN so ResendMessage uses Queue delivery.
    controller.update_state(|state| {
        state
            .conversation
            .apply_capabilities(Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN"])), true);
    });

    // Dispatch ResendMessage for local-1, switch away before acceptance, then release Ok(Accepted).
    let resend = {
        let controller = controller.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::ResendMessage {
                    text: "retry me".to_owned(),
                    item_id: Some("local-1".to_owned()),
                })
                .await
        })
    };
    backend.send_entered.notified().await;
    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close conversation");
    backend.send_release.notify_one();
    resend.await.expect("join resend").expect("resend ok");

    // local-1 must be retired from OutboxStore, backend persistence, and session_list.
    let remaining_outbox: Vec<String> = backend
        .saved_outbox
        .lock()
        .expect("saved outbox")
        .iter()
        .map(|entry| entry.client_id.clone())
        .collect();
    assert!(
        !remaining_outbox.contains(&"local-1".to_owned()),
        "switched-away queued resend must retire local-1 from backend outbox; remaining: {remaining_outbox:?}"
    );
    assert!(
        !session_row(&controller, "session-idle").has_failed_send,
        "switched-away queued resend must clear has_failed_send in session list"
    );
    assert!(
        !photo.exists(),
        "staging file for retired queued resend must be cleaned up"
    );
}

#[tokio::test]
async fn bug31_open_conversation_starts_observation_without_waiting_on_load_session_capabilities() {
    let entered = Arc::new(tokio::sync::Notify::new());
    let release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.last_session_entered = Some(Arc::clone(&entered));
    backend.last_session_release = Some(Arc::clone(&release));
    backend.session_capabilities = Some(delivery_capabilities(&["ENQUEUE_AFTER_RUN"]));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    let session = SessionRef::new("host", "session");

    let open = {
        let controller = controller.clone();
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::OpenConversation { session })
                .await
        })
    };
    entered.notified().await;

    // Wait briefly for start_observation to run while load_session_capabilities is still blocked.
    for _ in 0..20 {
        if backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst)
            >= 1
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        backend
            .observe_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "OpenConversation must start WatchSession observation without blocking on load_session_capabilities"
    );

    release.notify_one();
    open.await.expect("join open").expect("open ok");
    // Background capability load settles onto the still-open conversation.
    for _ in 0..20 {
        if controller
            .shared
            .state
            .lock()
            .expect("state")
            .conversation
            .capabilities()
            .is_some()
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        controller
            .shared
            .state
            .lock()
            .expect("state")
            .conversation
            .capabilities()
            .is_some(),
        "background load_session_capabilities must apply to the open conversation"
    );

    // Generation fence: switching away to another session before
    // load_session_capabilities resolves must NOT apply stale capabilities
    // from the first session onto the newly opened conversation.
    let other = SessionRef::new("host", "other-session");
    let open_first = {
        let controller = controller.clone();
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::OpenConversation { session })
                .await
        })
    };
    entered.notified().await;
    open_first.await.expect("join open_first").expect("ok");

    // Switch to `other`; its own load_session_capabilities parks behind `session`'s.
    let open_other = {
        let controller = controller.clone();
        let other = other.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::OpenConversation { session: other })
                .await
        })
    };
    entered.notified().await;
    open_other.await.expect("join open_other").expect("ok");
    assert_eq!(conversation(&controller).session, Some(other.clone()));

    // Release ONLY the first (stale) session's load_session_capabilities.
    release.notify_one();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert_eq!(conversation(&controller).session, Some(other.clone()));
    assert!(
        controller
            .shared
            .state
            .lock()
            .expect("state")
            .conversation
            .capabilities()
            .is_none(),
        "stale capabilities from the previous session must not apply to the newly opened session"
    );

    // Now release `other`'s own capability load and confirm it applies.
    release.notify_one();
    for _ in 0..20 {
        if controller
            .shared
            .state
            .lock()
            .expect("state")
            .conversation
            .capabilities()
            .is_some()
        {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert!(
        controller
            .shared
            .state
            .lock()
            .expect("state")
            .conversation
            .capabilities()
            .is_some(),
        "active session's own load_session_capabilities must apply"
    );

    // Also verify closing before stale capabilities resolve leaves conversation closed.
    let open_third = {
        let controller = controller.clone();
        let session = session.clone();
        tokio::spawn(async move {
            controller
                .dispatch(AppAction::OpenConversation { session })
                .await
        })
    };
    entered.notified().await;
    open_third.await.expect("join open_third").expect("ok");

    controller
        .dispatch(AppAction::CloseConversation)
        .await
        .expect("close before stale capabilities arrive");
    release.notify_one();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }
    assert!(
        conversation(&controller).session.is_none(),
        "closed conversation must remain closed after stale capabilities resolve"
    );
}

#[tokio::test]
async fn bug32_network_restored_starts_missing_or_finished_host_monitor_without_restarting_live_one(
) {
    let backend = Arc::new(BarrierBackend::new());
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);
    controller.update_state(|state| {
        state.shell.apply(paired_host_shell("host-a"));
    });

    // No host_monitor is running yet -> NetworkRestored must start one for host-a.
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored 1");
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "NetworkRestored must start host_monitor for the active host when none is running"
    );
    assert_eq!(
        backend
            .monitored_host_ids
            .lock()
            .expect("monitored hosts")
            .as_slice(),
        &[vec!["host-a".to_owned()]]
    );

    // While host_monitor is still alive for host-a, NetworkRestored must NOT restart it.
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored 2");
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "NetworkRestored must not abort or recreate an already-running host_monitor for the active host"
    );

    // Drop the backend monitor channels so the host_monitor task exits cleanly.
    backend.host_monitor.lock().expect("host monitor").take();
    for _ in 0..20 {
        tokio::task::yield_now().await;
    }

    // Now the monitor task has finished -> NetworkRestored must restart it.
    controller
        .dispatch(AppAction::NetworkRestored)
        .await
        .expect("network restored 3");
    assert_eq!(
        backend
            .start_monitor_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        2,
        "NetworkRestored must restart host_monitor after the previous monitor task finished"
    );
}

#[tokio::test]
async fn bug83_cloud_sign_out_aborts_monitor_observation_and_evicts_at_completion_cache() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    let account = crate::app_state::scenario::scenario_cloud_account();
    *backend.cloud_account.lock().expect("cloud account") = Some(account.clone());
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        signed_in: true,
        service: "whalerein_cloud".to_owned(),
        default_host: Some("host-cloud".to_owned()),
        hosts: vec![crate::api::HostInfo {
            host_id: "host-cloud".to_owned(),
            display_name: "Cloud Host".to_owned(),
            online: true,
            ..Default::default()
        }],
        cloud: crate::app_state::snapshot::CloudSnapshot {
            account: Some(account),
            ..Default::default()
        },
        ..Default::default()
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::CloudAuthComplete {
            callback_url: "whalerein://auth/callback?code=a&state=b".into(),
        })
        .await
        .expect("sign in");
    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-cloud".to_owned()],
        })
        .await
        .expect("start host monitor");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-cloud", "session-cloud"),
        })
        .await
        .expect("open conversation");
    // Seed `@` completion cache for the Cloud host.
    controller
        .shared
        .at_completion_cache
        .lock()
        .expect("at completion cache")
        .insert(
            ("host-cloud".to_owned(), String::new()),
            CachedAtCompletion {
                items: vec![bp131_remote_file_item()],
                fetched_at: std::time::Instant::now(),
            },
        );

    assert!(controller
        .shared
        .host_monitor
        .lock()
        .expect("host monitor")
        .is_some());
    assert!(controller
        .shared
        .observation
        .lock()
        .expect("observation")
        .is_some());

    controller
        .dispatch(AppAction::CloudSignOut)
        .await
        .expect("cloud sign out");

    assert!(
        controller
            .shared
            .host_monitor
            .lock()
            .expect("host monitor")
            .is_none(),
        "CloudSignOut must stop and clear the Cloud host monitor task"
    );
    assert!(
        controller
            .shared
            .observation
            .lock()
            .expect("observation")
            .is_none(),
        "CloudSignOut must abort and clear the Cloud conversation observation task"
    );
    assert!(
        !controller
            .shared
            .at_completion_cache
            .lock()
            .expect("at completion cache")
            .keys()
            .any(|(host_id, _)| host_id == "host-cloud"),
        "CloudSignOut must evict removed Cloud hosts from at_completion_cache"
    );

    // A late monitor snapshot sent on the old channel must not mutate shell state.
    let rev_after_sign_out = shell(&controller).revision;
    if let Some(channels) = backend.host_monitor.lock().expect("host monitor").as_ref() {
        let _ = channels
            .connections
            .try_send(crate::api::ConnectionSnapshot {
                host_id: "host-cloud".to_owned(),
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 999,
            });
    }
    for _ in 0..10 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shell(&controller).revision,
        rev_after_sign_out,
        "a late monitor snapshot for a removed Cloud host must not mutate shell state"
    );
}

#[tokio::test]
async fn bug83_remove_standalone_host_aborts_monitor_observation_and_evicts_at_completion_cache() {
    let mut backend = BarrierBackend::new();
    backend.observe_live = true;
    backend.shell_first = Some(paired_host_shell("host-a"));
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-a".to_owned()],
        })
        .await
        .expect("start host monitor");
    controller
        .dispatch(AppAction::OpenConversation {
            session: SessionRef::new("host-a", "session-a"),
        })
        .await
        .expect("open conversation");
    controller
        .shared
        .at_completion_cache
        .lock()
        .expect("at completion cache")
        .insert(
            ("host-a".to_owned(), String::new()),
            CachedAtCompletion {
                items: vec![bp131_remote_file_item()],
                fetched_at: std::time::Instant::now(),
            },
        );

    controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-a".to_owned(),
        })
        .await
        .expect("remove standalone host");

    assert!(
        controller
            .shared
            .host_monitor
            .lock()
            .expect("host monitor")
            .is_none(),
        "RemoveStandaloneHost must stop and clear the removed host's monitor task"
    );
    assert!(
        controller
            .shared
            .observation
            .lock()
            .expect("observation")
            .is_none(),
        "RemoveStandaloneHost must abort and clear the removed host's observation task"
    );
    assert!(
        !controller
            .shared
            .at_completion_cache
            .lock()
            .expect("at completion cache")
            .keys()
            .any(|(host_id, _)| host_id == "host-a"),
        "RemoveStandaloneHost must evict the removed host from at_completion_cache"
    );
}

#[tokio::test]
async fn bug86_cold_at_completion_debounces_rapid_keystrokes_while_bare_at_opens_immediately() {
    let mut backend = BarrierBackend::new();
    backend.remote_fs_browse = true;
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));
    let session = SessionRef::new("host-local", "session-idle");
    controller
        .shared
        .update(|state| state.conversation.open(&session));

    // 1. Bare `@` must still open and search immediately (0ms debounce).
    let bare_start = std::time::Instant::now();
    controller
        .dispatch(AppAction::UpdateComposerCursor {
            text: "@".to_owned(),
            cursor_utf16: 1,
        })
        .await
        .expect("bare @ update");
    assert!(
        bare_start.elapsed() < Duration::from_millis(80),
        "bare `@` must open immediately without waiting for the 120ms debounce"
    );
    assert_eq!(
        backend
            .search_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "bare `@` should issue 1 immediate workspace search"
    );

    // 2. With a cold `at_completion_cache`, 5 rapid non-empty `@` keystrokes
    // within 20ms must debounce to a single `search_workspace_files` RPC.
    controller
        .shared
        .at_completion_cache
        .lock()
        .expect("at completion cache")
        .clear();
    backend
        .search_calls
        .store(0, std::sync::atomic::Ordering::SeqCst);

    let mut handles = Vec::new();
    for text in ["@z", "@ze", "@zer", "@zero", "@zeros"] {
        let controller = Arc::clone(&controller);
        let text = text.to_owned();
        let cursor_utf16 = text.encode_utf16().count() as u32;
        handles.push(tokio::spawn(async move {
            controller
                .dispatch(AppAction::UpdateComposerCursor { text, cursor_utf16 })
                .await
        }));
        tokio::time::sleep(Duration::from_millis(3)).await;
    }
    for handle in handles {
        handle.await.expect("join").expect("dispatch ok");
    }

    assert_eq!(
        backend
            .search_calls
            .load(std::sync::atomic::Ordering::SeqCst),
        1,
        "rapid cold-cache `@` keystrokes must debounce to 1 search_workspace_files RPC, not 5"
    );
}

#[tokio::test]
async fn final_rev_host_removal_invalidates_in_flight_open_remote_browser_probe() {
    let caps_entered = Arc::new(tokio::sync::Notify::new());
    let caps_release = Arc::new(tokio::sync::Notify::new());
    let mut backend = BarrierBackend::new();
    backend.remote_fs_browse = true;
    backend.caps_entered = Some(Arc::clone(&caps_entered));
    backend.caps_release = Some(Arc::clone(&caps_release));
    backend.shell_first = Some(paired_host_shell("host-removed"));
    let backend = Arc::new(backend);
    let controller = Arc::new(AppController::new(
        Arc::clone(&backend) as Arc<dyn CoreBackend>
    ));

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");

    let controller_for_open = Arc::clone(&controller);
    let open_task = tokio::spawn(async move {
        controller_for_open
            .dispatch(AppAction::RemoteBrowser {
                action: crate::app_state::action::RemoteBrowserAction::Open {
                    host_id: "host-removed".to_owned(),
                    mode: crate::app_state::snapshot::AppRemoteBrowserMode::SingleDirectory,
                    initial_path: Some("/work".to_owned()),
                    workspace_path: Some("/work".to_owned()),
                    initial_selected_paths: Vec::new(),
                },
            })
            .await
    });

    // Wait until the capability probe is in flight.
    caps_entered.notified().await;

    // Remove the host while OpenRemoteBrowser is awaiting capabilities.
    controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-removed".to_owned(),
        })
        .await
        .expect("remove standalone host");

    // Release the in-flight capability probe and wait for OpenRemoteBrowser to finish.
    caps_release.notify_one();
    open_task.await.expect("join").expect("open ok");

    assert!(
        !controller
            .shared
            .state
            .lock()
            .expect("app state")
            .remote_browser
            .is_open(),
        "in-flight OpenRemoteBrowser probe must not resurrect remote_browser for a removed host"
    );
}

#[tokio::test]
async fn final_rev_partial_host_removal_keeps_surviving_hosts_monitored() {
    let mut backend = BarrierBackend::new();
    backend.shell_first = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        service: "standalone".to_owned(),
        default_host: Some("host-local".to_owned()),
        hosts: vec![
            crate::api::HostInfo {
                host_id: "host-cloud".to_owned(),
                display_name: "Cloud Host".to_owned(),
                online: true,
                ..Default::default()
            },
            crate::api::HostInfo {
                host_id: "host-local".to_owned(),
                display_name: "Local Host".to_owned(),
                online: true,
                ..Default::default()
            },
        ],
        ..Default::default()
    });
    backend.shell_after = Some(crate::app_state::backend::ShellStatus {
        paired: true,
        service: "standalone".to_owned(),
        default_host: Some("host-local".to_owned()),
        hosts: vec![crate::api::HostInfo {
            host_id: "host-local".to_owned(),
            display_name: "Local Host".to_owned(),
            online: true,
            ..Default::default()
        }],
        ..Default::default()
    });
    let backend = Arc::new(backend);
    let controller = AppController::new(Arc::clone(&backend) as Arc<dyn CoreBackend>);

    controller
        .dispatch(AppAction::RefreshShell)
        .await
        .expect("refresh shell");
    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec!["host-cloud".to_owned(), "host-local".to_owned()],
        })
        .await
        .expect("start multi-host monitor");

    // Remove only one of the two monitored hosts.
    controller
        .dispatch(AppAction::RemoveStandaloneHost {
            host_id: "host-cloud".to_owned(),
        })
        .await
        .expect("remove host-cloud");

    assert!(
        controller.shared.host_monitor_running_for("host-local"),
        "removing host-cloud must keep host-local monitored"
    );
    assert!(
        !controller.shared.host_monitor_running_for("host-cloud"),
        "removed host-cloud must be pruned from host_monitor handle"
    );

    // A live connection update for the surviving host must still be processed.
    if let Some(channels) = backend.host_monitor.lock().expect("host monitor").as_ref() {
        channels
            .connections
            .try_send(crate::api::ConnectionSnapshot {
                host_id: "host-local".to_owned(),
                state: crate::api::ConnectionState::Connected,
                code: None,
                since_unix_ms: 12345,
            })
            .expect("send surviving host connection");
    }
    for _ in 0..16 {
        tokio::task::yield_now().await;
    }
    let after = shell(&controller);
    let local = after
        .hosts
        .iter()
        .find(|h| h.host_id == "host-local")
        .expect("surviving host-local");
    assert_eq!(
        local.connection_state.as_deref(),
        Some("connected"),
        "surviving host-local must still receive live monitor updates after host-cloud removal"
    );
}
