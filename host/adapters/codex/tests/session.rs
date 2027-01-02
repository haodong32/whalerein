//! AC-14/AC-15 session, history and turn behavior against a fake App Server.

// The fake App Server binds a Unix socket, so these cases run on unix only.
#![cfg(unix)]

mod support;

use std::sync::Arc;
use std::time::Duration;

use serde_json::json;
use support::*;
use whalerein_hub::types::{
    Completeness, ExecutionOutcome, Interests, NativeCommand, NativeSessionId, NativeTurnId,
    RejectCode, TurnInput,
};
use whalerein_hub_codex::AgentAdapter;

fn session(id: &str) -> NativeSessionId {
    NativeSessionId(id.into())
}

#[tokio::test]
async fn two_clients_share_one_server_and_observe_the_same_turn() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "existing question").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let adapter = external_adapter(&store, &server.socket, &binary);
    let first = attach_connection(&adapter, &server.socket).await;
    let second = attach_connection(&adapter, &server.socket).await;
    wait_until_clients(&server, 2).await;

    let page = first.list_sessions(None).await.unwrap();
    assert_eq!(page.completeness, Completeness::Complete);
    let summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id == session(&thread))
        .expect("thread listed");
    // An external App Server serves a shared store: listing it proves
    // store-level visibility, not instance scope.
    assert!(!summary.scope.proved_membership);
    assert!(!summary.verified_target);
    assert_eq!(summary.title, "existing question");

    let mut watch = second
        .watch(
            &session(&thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();

    // A terminal starts a turn; both clients are connected to the same server.
    let turn = server.terminal_turn(&thread, "from the terminal").await;
    server
        .complete_turn(&thread, &turn, "terminal answer")
        .await;

    let texts = collect_until(&mut watch, |texts| {
        texts.iter().any(|text| text == "from the terminal")
            && texts.iter().any(|text| text == "terminal answer")
    })
    .await;
    assert!(texts.iter().any(|text| text == "from the terminal"));
    assert!(texts.iter().any(|text| text == "terminal answer"));
    // Provisional deltas are not published as committed history.
    assert!(!texts.iter().any(|text| text.contains("streaming")));

    let history = first
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    assert!(history.complete);
    assert!(history
        .messages
        .iter()
        .any(|message| message.text == "terminal answer"));
}

#[tokio::test]
async fn watch_opened_mid_turn_replays_already_emitted_prompt() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "existing question").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());

    let adapter = external_adapter(&store, &server.socket, &binary);
    let conn = attach_connection(&adapter, &server.socket).await;
    wait_until_clients(&server, 1).await;

    // Start a turn BEFORE opening the watch so the user prompt item/completed
    // is processed and recorded in active_turn_items while no watcher exists.
    let turn = server.terminal_turn(&thread, "mid-turn prompt").await;
    for _ in 0..100 {
        if let Ok(state) = conn.read_state(&session(&thread)).await {
            if state.turn.is_some() {
                break;
            }
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }

    let mut watch = conn
        .watch(
            &session(&thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();

    server
        .complete_turn(&thread, &turn, "mid-turn answer")
        .await;

    let texts = collect_until(&mut watch, |texts| {
        texts.iter().any(|text| text == "mid-turn prompt")
            && texts.iter().any(|text| text == "mid-turn answer")
    })
    .await;
    let prompt_pos = texts
        .iter()
        .position(|text| text == "mid-turn prompt")
        .expect("mid-turn prompt must be replayed");
    let answer_pos = texts
        .iter()
        .position(|text| text == "mid-turn answer")
        .expect("mid-turn answer must arrive");
    assert!(
        prompt_pos < answer_pos,
        "prompt must precede answer: {texts:?}"
    );
}

#[tokio::test]
async fn send_is_accepted_then_committed_and_receipt_names_the_turn() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "req-1".into(),
            session: session(&thread),
            input: TurnInput::Text("hello from the hub".into()),
        })
        .await
        .unwrap();
    let ExecutionOutcome::Confirmed(receipt) = outcome else {
        panic!("expected acceptance, got {outcome:?}");
    };
    assert!(!receipt.native_receipt.is_empty());

    // Wait for the fake's auto-completion, then read committed history.
    let mut history = None;
    for _ in 0..100 {
        let page = connection
            .read_history(&session(&thread), None, 50)
            .await
            .unwrap();
        if page
            .messages
            .iter()
            .any(|message| message.text.contains("reply"))
        {
            history = Some(page);
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    let history = history.expect("committed assistant reply");
    assert!(history
        .messages
        .iter()
        .any(|message| message.role == "user" && message.text == "hello from the hub"));
    assert!(history
        .messages
        .iter()
        .any(|message| message.role == "assistant" && message.text.contains("reply")));
}

#[tokio::test]
async fn steer_and_interrupt_require_the_exact_active_turn() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    store
        .auto_complete
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let ExecutionOutcome::Confirmed(receipt) = connection
        .execute(NativeCommand::Send {
            request_id: "req-1".into(),
            session: session(&thread),
            input: TurnInput::Text("keep this turn open".into()),
        })
        .await
        .unwrap()
    else {
        panic!("send should be accepted");
    };
    let turn = receipt.native_receipt;

    let wrong = connection
        .execute(NativeCommand::Send {
            request_id: "req-2".into(),
            session: session(&thread),
            input: TurnInput::Steer {
                turn: NativeTurnId("turn-does-not-exist".into()),
                text: "wrong".into(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(
        wrong,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));

    let correct = connection
        .execute(NativeCommand::Send {
            request_id: "req-3".into(),
            session: session(&thread),
            input: TurnInput::Steer {
                turn: NativeTurnId(turn.clone()),
                text: "steer this turn".into(),
            },
        })
        .await
        .unwrap();
    assert!(matches!(correct, ExecutionOutcome::Confirmed(_)));

    let stale_interrupt = connection
        .execute(NativeCommand::Interrupt {
            session: session(&thread),
            turn: Some(NativeTurnId("turn-does-not-exist".into())),
        })
        .await
        .unwrap();
    assert!(matches!(
        stale_interrupt,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));

    let interrupted = connection
        .execute(NativeCommand::Interrupt {
            session: session(&thread),
            turn: Some(NativeTurnId(turn)),
        })
        .await
        .unwrap();
    assert!(matches!(interrupted, ExecutionOutcome::Confirmed(_)));

    let state = connection.read_state(&session(&thread)).await.unwrap();
    assert_eq!(state.phase, "idle");
}

#[tokio::test]
async fn send_without_a_turn_id_cannot_interrupt_and_does_not_dispatch() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let outcome = connection
        .execute(NativeCommand::Interrupt {
            session: session(&thread),
            turn: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));
    assert!(!store
        .log_entries()
        .await
        .iter()
        .any(|entry| entry == "turn/interrupt"));
}

#[tokio::test]
async fn interrupt_resolves_an_active_turn_started_before_the_adapter_attached() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    store
        .auto_complete
        .store(false, std::sync::atomic::Ordering::SeqCst);
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    // A turn started by another client (for example a Codex terminal) before
    // this Hub attached. No `turn/started` notification was delivered to the
    // new connection, so the adapter must discover the active turn natively.
    let active_turn = server.terminal_turn(&thread, "already running").await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let outcome = connection
        .execute(NativeCommand::Interrupt {
            session: session(&thread),
            turn: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(outcome, ExecutionOutcome::Confirmed(_)),
        "an observed native active turn must interrupt without an explicit id: {outcome:?}"
    );
    assert!(
        store
            .log_entries()
            .await
            .iter()
            .any(|entry| entry == "turn/interrupt"),
        "the adapter must dispatch turn/interrupt for the resolved active turn"
    );
    let state = connection.read_state(&session(&thread)).await.unwrap();
    assert_eq!(
        state.phase, "idle",
        "active turn {active_turn} must be settled"
    );
    assert!(
        state.turn.is_none(),
        "the interrupted turn must not remain reported as active"
    );
}

#[tokio::test]
async fn unknown_thread_is_rejected_without_creating_state() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "req".into(),
            session: session("thr-missing"),
            input: TurnInput::Text("hello".into()),
        })
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Rejected {
            code: RejectCode::NotFound,
            ..
        }
    ));
}

#[tokio::test]
async fn state_for_an_unknown_thread_proves_not_found_instead_of_a_phantom_idle() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    // The App Server proves the thread does not exist ("invalid thread id").
    // State must surface that as a definite not-found, matching the history
    // read, instead of a plausible idle state for a phantom session.
    let state = connection.read_state(&session("thr-missing")).await;
    assert!(
        matches!(
            state,
            Err(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "unexpected state for an unknown thread: {state:?}"
    );
    let history = connection
        .read_history(&session("thr-missing"), None, 10)
        .await;
    assert!(
        matches!(
            history,
            Err(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "unexpected history for an unknown thread: {history:?}"
    );
}

#[tokio::test]
async fn transport_loss_before_send_is_a_definite_failure_and_never_sends() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    server.disconnect_all().await;
    wait_for_dead_transport(&connection).await;

    // The pre-dispatch `thread/resume` never entered the writer queue and is a
    // load, not a durable mutation: the adapter reports a definite rejection
    // instead of an uncertain "may have been sent".
    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "req-not-sent".into(),
            session: session(&thread),
            input: TurnInput::Text("must not be sent".into()),
        })
        .await
        .expect("a pre-dispatch load failure must be a definite outcome");
    let ExecutionOutcome::Rejected { code, detail } = outcome else {
        panic!("a send that never reached the transport must be a definite rejection: {outcome:?}");
    };
    assert_eq!(code, RejectCode::Internal);
    assert!(
        detail.contains("could not be loaded before the command was dispatched"),
        "the rejection must name the pre-dispatch load failure: {detail}"
    );
    let turn_starts = store
        .log_entries()
        .await
        .iter()
        .filter(|entry| *entry == "turn/start")
        .count();
    assert_eq!(
        turn_starts, 0,
        "a send that was not sent must not be replayed"
    );
}

#[tokio::test]
async fn transport_loss_after_send_is_unknown() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter_with_timeout(
        &store,
        &server.socket,
        &binary,
        store.home.clone(),
        Duration::from_millis(150),
    );
    let connection = attach_connection(&adapter, &server.socket).await;
    store
        .override_method("turn/start", support::Override::Silence)
        .await;

    // The frame reached the fake (the server logged it) but no reply arrived:
    // the native effect is genuinely uncertain and must not be reported as a
    // definite rejection.
    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "req-maybe".into(),
            session: session(&thread),
            input: TurnInput::Text("may have started".into()),
        })
        .await
        .unwrap();
    assert!(
        outcome.is_unknown(),
        "a sent mutation whose reply was lost is unknown: {outcome:?}"
    );
    wait_for_log(&store, "turn/start").await;
}

#[tokio::test]
async fn inventory_is_paginated_at_a_fixed_cut() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    for index in 0..30 {
        store
            .seed_thread("/tmp/project", &format!("thread {index}"))
            .await;
    }
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let first = connection.list_sessions(None).await.unwrap();
    assert_eq!(first.sessions.len(), 25);
    assert_eq!(first.completeness, Completeness::Partial);
    let cursor = first.next_cursor.clone().expect("next cursor");

    let second = connection.list_sessions(Some(cursor)).await.unwrap();
    assert_eq!(second.sessions.len(), 5);
    assert_eq!(second.completeness, Completeness::Complete);
    assert!(second.next_cursor.is_none());
}

#[tokio::test]
async fn history_pages_use_the_native_cursor_and_report_completeness() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_turns("/tmp/project", 3).await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let first = connection
        .read_history(&session(&thread), None, 2)
        .await
        .unwrap();
    assert!(!first.complete);
    assert_eq!(first.messages.len(), 2);
    let head = first.head_cursor.clone().expect("attested head cursor");
    let cursor = first.next_cursor.expect("next history cursor");
    let second = connection
        .read_history_at(&session(&thread), Some(cursor), Some(head.clone()), 2)
        .await
        .unwrap();
    assert!(!second.complete);
    assert_eq!(second.head_cursor, Some(head.clone()));
    assert_eq!(second.messages.len(), 2);
    let cursor = second.next_cursor.expect("second history cursor");
    let third = connection
        .read_history_at(&session(&thread), Some(cursor), Some(head.clone()), 2)
        .await
        .unwrap();
    assert!(third.complete);
    assert_eq!(third.head_cursor, Some(head));
    assert!(third.next_cursor.is_none());
    assert_eq!(third.messages.len(), 2);
}

#[tokio::test]
async fn deferred_thread_has_empty_complete_history_and_idle_state() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_empty_thread("/tmp/project").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let history = connection
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    assert!(history.complete);
    assert!(history.messages.is_empty());
    let state = connection.read_state(&session(&thread)).await.unwrap();
    assert_eq!(state.phase, "idle");
    assert!(state.selected_model.is_none());
}

#[tokio::test]
async fn reconnect_rejoins_the_same_store_with_a_new_incarnation() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let thread = store.seed_thread("/tmp/project", "persisted").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);

    let first = attach_external(&adapter, &server.socket).await;
    let first_identity = first.identity.clone();
    let history = first
        .connection
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    assert!(history.complete);

    // Server restart on the same path and store.
    let socket = server.socket.clone();
    server.shutdown().await;
    let restarted = FakeServer::start_at(Arc::clone(&store), socket).await;
    let second = attach_external(&adapter, &restarted.socket).await;

    assert_eq!(second.identity.registration, first_identity.registration);
    assert_ne!(second.identity.incarnation, first_identity.incarnation);
    let history = second
        .connection
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    assert!(history
        .messages
        .iter()
        .any(|message| message.text == "persisted"));

    // A new turn can continue the persisted thread after restart.
    let outcome = second
        .connection
        .execute(NativeCommand::Send {
            request_id: "after-restart".into(),
            session: session(&thread),
            input: TurnInput::Text("continue".into()),
        })
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
}

#[tokio::test]
async fn shared_store_requires_explicit_owner_consent() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let local = store.seed_thread("/tmp/project", "local").await;
    let foreign = store.seed_foreign_thread("/tmp/other", "foreign").await;
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let page = connection.list_sessions(None).await.unwrap();
    let local_summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id == session(&local))
        .unwrap();
    let foreign_summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id == session(&foreign))
        .unwrap();

    assert!(!local_summary.scope.proved_membership);
    assert!(!local_summary.verified_target);
    assert!(local_summary
        .scope
        .evidence
        .contains("explicit owner consent"));

    assert!(!foreign_summary.scope.proved_membership);
    assert!(!foreign_summary.verified_target);
    assert!(foreign_summary
        .scope
        .evidence
        .contains("outside the configured Codex home"));
}

#[tokio::test]
async fn identity_mismatch_is_refused_not_adopted() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    // Configure the endpoint for a different store than the server reports.
    let adapter = external_adapter_with_home(
        &store,
        &server.socket,
        &binary,
        directory.path().join("other-home"),
    );
    let descriptor = format!("unix:{}", server.socket.display());
    let candidate = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.endpoint.descriptor == descriptor)
        .unwrap();
    let error = match adapter.attach(&candidate).await {
        Ok(_) => panic!("a mismatched data root must not attach"),
        Err(error) => error,
    };
    assert!(format!("{error}").contains("Codex home"), "{error}");
}

#[tokio::test]
async fn created_thread_is_listed_before_its_first_turn_without_disclosing_other_loaded_threads() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;

    let created = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-1".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: None,
            preset: None,
        })
        .await
        .unwrap();
    assert!(created.native_id.0.starts_with("thr-"));

    // Codex does not index the new thread until it persists its first turn.
    store
        .override_method(
            "thread/list",
            support::Override::Result(json!({"data": []})),
        )
        .await;
    store
        .override_method(
            "thread/loaded/list",
            support::Override::Result(json!({
                "data": [created.native_id.0, "other-client-thread"]
            })),
        )
        .await;
    let page = connection.list_sessions(None).await.unwrap();
    assert_eq!(page.completeness, Completeness::Complete);
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].native_id, created.native_id);
    assert!(page.sessions[0].verified_target);

    let page = connection.list_sessions(None).await.unwrap();
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].native_id, created.native_id);
}

#[tokio::test]
async fn a_shared_store_thread_is_verified_only_on_the_connection_that_created_it() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let first = attach_connection(&adapter, &server.socket).await;
    let second = attach_connection(&adapter, &server.socket).await;

    let created = first
        .create_session(whalerein_hub::CreateRequest {
            request_id: "shared-create".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: None,
            preset: None,
        })
        .await
        .unwrap();

    let first_page = first.list_sessions(None).await.unwrap();
    let owned = first_page
        .sessions
        .iter()
        .find(|summary| summary.native_id == created.native_id)
        .expect("creator lists its thread");
    assert!(!owned.scope.proved_membership);
    assert!(owned.verified_target);

    let second_page = second.list_sessions(None).await.unwrap();
    let other = second_page
        .sessions
        .iter()
        .find(|summary| summary.native_id == created.native_id)
        .expect("sibling lists the shared thread");
    assert!(!other.scope.proved_membership);
    assert!(!other.verified_target);
}
