//! Focused connector coverage: native approvals/questions, model selection,
//! forks, error mapping, read/write layering, live text and the local/external
//! attach lifecycles.
//!
//! Every fixture is an in-process fake App Server or a local temp-dir script;
//! no test contacts a real Codex build or the network.

// The fake App Server binds a Unix socket, so these cases run on unix only.
#![cfg(unix)]

mod support;

use std::path::{Path, PathBuf};
use std::sync::Arc;
use std::time::Duration;

use support::*;
use whalerein_hub::types::{
    Decision, ExecutionOutcome, HistoryCursor, Interests, LiveUpdate, NativeCommand,
    NativeSessionId, NativeTurnId, QuestionAnswer, RejectCode, SourceEvent, StoreKind, TurnInput,
};
use whalerein_hub_codex::{
    AgentAdapter, AgentConnection, CodexAdapter, CodexAdapterConfig, ExternalEndpoint,
};

fn session(id: &str) -> NativeSessionId {
    NativeSessionId(id.into())
}

async fn next_notice(
    watch: &mut whalerein_hub::WatchStream,
) -> whalerein_hub::types::NoticeContent {
    use whalerein_hub::types::HistoryBlock;

    match next_event(watch).await {
        SourceEvent::HistoryBatch { messages, .. } => {
            let message = messages
                .into_iter()
                .find(|message| message.role == "notice")
                .expect("a notice message");
            match message.blocks.into_iter().next() {
                Some(HistoryBlock::Notice(notice)) => notice,
                other => panic!("unexpected notice block: {other:?}"),
            }
        }
        other => panic!("unexpected {other:?}"),
    }
}

fn position(log: &[String], method: &str) -> Option<usize> {
    log.iter().position(|entry| entry == method)
}

fn assert_order(log: &[String], before: &str, after: &str) {
    let before_index =
        position(log, before).unwrap_or_else(|| panic!("{before} was not sent: {log:?}"));
    let after_index =
        position(log, after).unwrap_or_else(|| panic!("{after} was not sent: {log:?}"));
    assert!(
        before_index < after_index,
        "{before} must precede {after}: {log:?}"
    );
}

async fn external_harness(
    directory: &Path,
) -> (
    Arc<FakeStore>,
    FakeServer,
    CodexAdapter,
    Arc<dyn AgentConnection>,
) {
    let store = FakeStore::new(directory.join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory);
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;
    (store, server, adapter, connection)
}

// ---------------------------------------------------------------------------
// Model catalog and selection.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn models_are_listed_once_and_cached() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;

    let catalog = connection.models(&session("s1")).await.unwrap();
    assert_eq!(catalog.groups[0].id, "codex");
    assert_eq!(catalog.groups[0].models.len(), 3);
    let first = &catalog.groups[0].models[0];
    assert_eq!(first.id, "model-a");
    assert_eq!(first.label, "Model A");
    assert_eq!(first.efforts, vec!["low", "medium", "high"]);
    assert_eq!(first.default_effort.as_deref(), Some("medium"));

    let again = connection.models(&session("s1")).await.unwrap();
    assert_eq!(again.groups[0].models.len(), 3);
    let calls = store
        .log_entries()
        .await
        .iter()
        .filter(|entry| *entry == "model/list")
        .count();
    assert_eq!(calls, 1, "the catalog is cached per connection");
}

#[tokio::test]
async fn model_catalog_follows_native_pagination() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    store
        .override_method(
            "model/list",
            Override::Result(serde_json::json!({
                "data": [{
                    "id": "page-one",
                    "displayName": "Page One",
                    "defaultReasoningEffort": "low",
                    "supportedReasoningEfforts": [{"reasoningEffort": "low"}],
                }],
                "nextCursor": "2",
            })),
        )
        .await;
    store
        .override_method(
            "model/list",
            Override::Result(serde_json::json!({
                "data": [{
                    "id": "page-two",
                    "displayName": "Page Two",
                    "defaultReasoningEffort": "high",
                    "supportedReasoningEfforts": [],
                }],
                "nextCursor": null,
            })),
        )
        .await;

    let catalog = connection.models(&session("s1")).await.unwrap();
    assert_eq!(
        catalog.groups[0]
            .models
            .iter()
            .map(|model| model.id.as_str())
            .collect::<Vec<_>>(),
        vec!["page-one", "page-two"]
    );
    let calls = store
        .log_entries()
        .await
        .iter()
        .filter(|entry| *entry == "model/list")
        .count();
    assert_eq!(calls, 2);
}

/// Passive model read for a session the client discovered through inventory.
///
/// `thread/list` carries no model selection; only `thread/resume` reports the
/// native `model`/`reasoningEffort`. Listing a persisted thread caches its
/// metadata (which includes no selection), so a later `read_state`/`read_model`
/// must still report what the native session actually uses.
#[tokio::test]
async fn listed_sessions_report_their_native_model_selection() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);

    let page = connection.list_sessions(None).await.unwrap();
    assert!(page.sessions.iter().any(|row| row.native_id == target));

    let state = connection.read_state(&target).await.unwrap();
    assert_eq!(
        state.selected_model.as_deref(),
        Some("codex/model-a"),
        "a listed session must report its native selected model: {state:?}"
    );
    assert_eq!(
        state.selected_effort.as_deref(),
        Some("medium"),
        "a listed session must report its native reasoning effort: {state:?}"
    );
}

#[tokio::test]
async fn set_model_checks_effort_catalog_and_native_acknowledgement() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);
    connection.list_sessions(None).await.unwrap();

    let effort = connection
        .execute(NativeCommand::SetModel {
            session: target.clone(),
            model: "codex/model-b".into(),
            effort: Some("high".into()),
        })
        .await
        .unwrap();
    assert!(matches!(
        effort,
        ExecutionOutcome::Rejected {
            code: RejectCode::Unsupported,
            ..
        }
    ));

    let unknown = connection
        .execute(NativeCommand::SetModel {
            session: target.clone(),
            model: "not-a-model".into(),
            effort: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        unknown,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));

    let confirmed = connection
        .execute(NativeCommand::SetModel {
            session: target.clone(),
            model: "model-b".into(),
            effort: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        confirmed,
        ExecutionOutcome::Confirmed(receipt) if receipt.native_receipt == "model-b"
    ));
    let state = connection.read_state(&target).await.unwrap();
    assert_eq!(state.selected_model.as_deref(), Some("codex/model-b"));
}

#[tokio::test]
async fn set_model_reports_native_mismatch_and_rejection() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);
    // Warm the catalog cache.
    let _ = connection.models(&target).await.unwrap();

    // The first resumed response loads the thread for the write; a second
    // `thread/resume` carries the selection and reports the native model.
    let native_model = serde_json::json!({
        "thread": {"id": target.0, "preview": "", "updatedAt": 0},
        "model": "model-a",
    });
    store
        .override_method("thread/resume", Override::Result(native_model.clone()))
        .await;
    store
        .override_method("thread/resume", Override::Result(native_model))
        .await;
    let mismatch = connection
        .execute(NativeCommand::SetModel {
            session: target.clone(),
            model: "model-b".into(),
            effort: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        mismatch,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));

    store
        .override_method(
            "thread/resume",
            Override::Error(-32600, "invalid thread id: s1".into()),
        )
        .await;
    let rejected = connection
        .execute(NativeCommand::SetModel {
            session: target,
            model: "model-b".into(),
            effort: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        rejected,
        ExecutionOutcome::Rejected {
            code: RejectCode::NotFound,
            ..
        }
    ));
}

// ---------------------------------------------------------------------------
// Forks and unsupported queue/attachment verbs.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn fork_rejects_boundaries_and_parent_identity() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let parent = store.seed_thread("/tmp/project", "seed").await;

    let boundary = connection
        .execute(NativeCommand::Fork {
            session: session(&parent),
            from_turn: Some(NativeTurnId("turn-0001".into())),
        })
        .await
        .unwrap();
    assert!(matches!(
        boundary,
        ExecutionOutcome::Rejected {
            code: RejectCode::Unsupported,
            ..
        }
    ));

    store
        .override_method(
            "thread/fork",
            Override::Result(serde_json::json!({
                "thread": {"id": parent, "preview": "seed", "updatedAt": 0},
                "model": "model-a",
            })),
        )
        .await;
    let conflict = connection
        .execute(NativeCommand::Fork {
            session: session(&parent),
            from_turn: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        conflict,
        ExecutionOutcome::Rejected {
            code: RejectCode::Internal,
            ..
        }
    ));

    // A missing thread is only reached for a write after the loading resume;
    // let that load succeed so the native fork rejection is what surfaces.
    store
        .override_method(
            "thread/resume",
            Override::Result(serde_json::json!({
                "thread": {"id": "missing", "preview": "", "updatedAt": 0},
                "model": "model-a",
            })),
        )
        .await;
    store
        .override_method(
            "thread/fork",
            Override::Error(-32600, "invalid thread id: missing".into()),
        )
        .await;
    let rejected = connection
        .execute(NativeCommand::Fork {
            session: session("missing"),
            from_turn: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        rejected,
        ExecutionOutcome::Rejected {
            code: RejectCode::NotFound,
            ..
        }
    ));
}

#[tokio::test]
async fn successful_fork_creates_a_distinct_session() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let parent = store.seed_thread("/tmp/project", "seed").await;

    let outcome = connection
        .execute(NativeCommand::Fork {
            session: session(&parent),
            from_turn: None,
        })
        .await
        .unwrap();
    let ExecutionOutcome::Confirmed(receipt) = outcome else {
        panic!("fork should be confirmed");
    };
    assert_ne!(receipt.native_receipt, parent);
    let page = connection.list_sessions(None).await.unwrap();
    assert!(page
        .sessions
        .iter()
        .any(|summary| summary.native_id == session(&receipt.native_receipt)));
}

#[tokio::test]
async fn queue_and_attachment_verbs_are_rejected_as_unsupported() {
    let directory = tempfile::tempdir().unwrap();
    let (_store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let id = session("s1");
    let commands = vec![
        NativeCommand::QueueList {
            session: id.clone(),
        },
        NativeCommand::QueueEdit {
            session: id.clone(),
            item: "i".into(),
            text: "t".into(),
        },
        NativeCommand::QueueRemove {
            session: id.clone(),
            item: "i".into(),
        },
        NativeCommand::QueuePromote {
            session: id.clone(),
            item: "i".into(),
        },
        NativeCommand::AttachmentOpen {
            session: id.clone(),
            attachment: "a".into(),
        },
        NativeCommand::AttachmentPull {
            handle: "h".into(),
            offset: 0,
            len: 1,
        },
        NativeCommand::AttachmentClose { handle: "h".into() },
    ];
    for command in commands {
        let outcome = connection.execute(command).await.unwrap();
        assert!(matches!(
            outcome,
            ExecutionOutcome::Rejected {
                code: RejectCode::Unsupported,
                ..
            }
        ));
    }
    assert!(matches!(
        connection.queue(&id).await,
        Err(whalerein_hub_codex::AdapterError::Unsupported)
    ));
}

// ---------------------------------------------------------------------------
// Malformed native payloads and transport loss.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn malformed_turn_payloads_are_protocol_errors() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);

    store
        .override_method(
            "turn/start",
            Override::Result(serde_json::json!({"turn": 5})),
        )
        .await;
    let error = connection
        .execute(NativeCommand::Send {
            request_id: "r1".into(),
            session: target.clone(),
            input: TurnInput::Text("hello".into()),
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub_codex::AdapterError::Protocol(_)
    ));

    store
        .override_method(
            "turn/steer",
            Override::Result(serde_json::json!({"turnId": 7})),
        )
        .await;
    let error = connection
        .execute(NativeCommand::Send {
            request_id: "r2".into(),
            session: target,
            input: TurnInput::Steer {
                turn: NativeTurnId("turn-0001".into()),
                text: "steer".into(),
            },
        })
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub_codex::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn transport_loss_before_dispatch_rejects_interrupt_fork_and_set_model() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);
    // Warm the model catalog while the transport is alive so SetModel reaches
    // the pre-dispatch session load instead of failing its catalog preflight.
    let _ = connection.models(&target).await.unwrap();
    server.disconnect_all().await;
    wait_for_dead_transport(&connection).await;

    // Neither mutation frame entered the writer queue: the failing pre-dispatch
    // load is not a durable mutation, so both are definite rejections.
    let interrupt = connection
        .execute(NativeCommand::Interrupt {
            session: target.clone(),
            turn: Some(NativeTurnId("turn-1".into())),
        })
        .await
        .expect("a pre-dispatch load failure must be a definite outcome");
    let ExecutionOutcome::Rejected { code, detail } = interrupt else {
        panic!("an interrupt whose resume never reached the transport must be a definite rejection: {interrupt:?}");
    };
    assert_eq!(code, RejectCode::Internal);
    assert!(
        detail.contains("could not be loaded before the command was dispatched"),
        "{detail}"
    );

    let fork = connection
        .execute(NativeCommand::Fork {
            session: target.clone(),
            from_turn: None,
        })
        .await
        .expect("a pre-dispatch load failure must be a definite outcome");
    let ExecutionOutcome::Rejected { code, detail } = fork else {
        panic!("a fork whose resume never reached the transport must be a definite rejection: {fork:?}");
    };
    assert_eq!(code, RejectCode::Internal);
    assert!(
        detail.contains("could not be loaded before the command was dispatched"),
        "{detail}"
    );

    let selection = connection
        .execute(NativeCommand::SetModel {
            session: target,
            model: "model-b".into(),
            effort: None,
        })
        .await
        .expect("a pre-dispatch load failure must be a definite outcome");
    let ExecutionOutcome::Rejected { code, detail } = selection else {
        panic!("a model selection whose resume never reached the transport must be a definite rejection: {selection:?}");
    };
    assert_eq!(code, RejectCode::Internal);
    assert!(
        detail.contains("could not be loaded before the command was dispatched"),
        "{detail}"
    );

    let log = store.log_entries().await;
    assert!(!log.iter().any(|entry| entry == "thread/resume"));
    assert!(!log.iter().any(|entry| entry == "turn/interrupt"));
    assert!(!log.iter().any(|entry| entry == "thread/fork"));
}

#[tokio::test]
async fn transport_loss_before_create_is_a_definite_failure() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    server.disconnect_all().await;
    wait_for_dead_transport(&connection).await;

    let error = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-not-sent".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: None,
            preset: None,
        })
        .await
        .expect_err("a dead connection cannot create a session");
    assert!(
        matches!(
            error,
            whalerein_hub_codex::AdapterError::Rejected(RejectCode::Internal)
        ),
        "a create that never reached the transport must be definite, not uncertain: {error:?}"
    );
    assert!(!store
        .log_entries()
        .await
        .iter()
        .any(|entry| entry == "thread/start"));
}

#[tokio::test]
async fn set_model_preflight_failure_is_definite_and_never_selects() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);
    store
        .override_method(
            "model/list",
            Override::Error(-32000, "catalog exploded".into()),
        )
        .await;

    let outcome = connection
        .execute(NativeCommand::SetModel {
            session: target,
            model: "model-a".into(),
            effort: None,
        })
        .await
        .expect("a preflight failure must be a definite outcome, not an uncertain error");
    assert!(
        matches!(
            outcome,
            ExecutionOutcome::Rejected {
                code: RejectCode::Internal,
                ..
            }
        ),
        "a catalog read failure before selection is a definite failure: {outcome:?}"
    );
    assert!(
        !store
            .log_entries()
            .await
            .iter()
            .any(|entry| entry == "thread/resume"),
        "the selection must not be dispatched when the preflight failed"
    );
}

#[tokio::test]
async fn interrupt_resolution_failure_is_definite_and_never_dispatches() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let target = session(&store.seed_thread("/tmp/project", "seed").await);
    connection.list_sessions(None).await.unwrap();
    // No cached active turn: resolving it fails before turn/interrupt is sent.
    store
        .override_method(
            "thread/turns/list",
            Override::Error(-32000, "turn inventory exploded".into()),
        )
        .await;

    let outcome = connection
        .execute(NativeCommand::Interrupt {
            session: target,
            turn: None,
        })
        .await
        .expect("a resolution failure must be a definite outcome, not an uncertain error");
    assert!(
        matches!(
            outcome,
            ExecutionOutcome::Rejected {
                code: RejectCode::Internal,
                ..
            }
        ),
        "a failed active-turn read before interrupt dispatch is a definite failure: {outcome:?}"
    );
    assert!(
        !store
            .log_entries()
            .await
            .iter()
            .any(|entry| entry == "turn/interrupt"),
        "turn/interrupt must not be dispatched when resolution failed"
    );
}

#[tokio::test]
async fn a_silent_native_request_times_out_as_a_transport_error() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = external_adapter(&store, &server.socket, &binary);
    let connection = attach_connection(&adapter, &server.socket).await;
    store
        .override_method("thread/list", Override::Silence)
        .await;
    let error = connection.list_sessions(None).await.unwrap_err();
    assert!(matches!(
        error,
        whalerein_hub_codex::AdapterError::Transport(detail) if detail.contains("timeout")
    ));
}

// ---------------------------------------------------------------------------
// Native approvals and questions.
// ---------------------------------------------------------------------------

fn external_adapter_with_ttl(
    store: &FakeStore,
    socket: &Path,
    binary: &Path,
    approval_ttl: Duration,
) -> CodexAdapter {
    let local_home = tempfile::tempdir().unwrap().keep();
    CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary.to_path_buf()),
        codex_home: Some(local_home),
        label: "Fake Codex".into(),
        externals: vec![ExternalEndpoint {
            label: "Fake Codex".into(),
            descriptor: format!("unix:{}", socket.display()),
            data_root: store.home.clone(),
            store_id: None,
            opt_in: false,
            expected_account: None,
        }],
        allow_unverified_version: false,
        request_timeout: Duration::from_secs(3),
        approval_ttl,
        launch_timeout: Duration::from_secs(3),
    })
}

#[tokio::test]
async fn approval_round_trip_writes_accept_and_rejects_duplicates() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let call = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let approvals = wait_for_approvals(&connection, Some(&session(&thread)), 1).await;
    let request = approvals[0].clone();
    assert_eq!(request.tool_name, "commandExecution");
    assert_eq!(request.call_id, "item-1");
    assert_eq!(request.reason, "needs to remove the build directory");
    assert_eq!(request.turn, Some(NativeTurnId("turn-1".into())));

    let outcome = connection
        .resolve_approval(&request, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Confirmed(receipt) if receipt.native_receipt.starts_with("approval:")
    ));
    assert_eq!(call.response().await["decision"], "accept");

    let duplicate = connection
        .resolve_approval(&request, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        duplicate,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn file_change_approval_uses_the_grant_root_and_declines() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let call = server
        .request_file_change(&thread, "turn-2", "item-2")
        .await;
    let approvals = wait_for_approvals(&connection, Some(&session(&thread)), 1).await;
    let request = approvals[0].clone();
    assert_eq!(request.tool_name, "fileChange");
    assert_eq!(request.reason, "write outside the workspace");
    let outcome = connection
        .resolve_approval(&request, Decision::Reject)
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    assert_eq!(call.response().await["decision"], "decline");

    // Without a reason the grant root becomes the displayed reason.
    let _ = server
        .request_raw(
            "item/fileChange/requestApproval",
            serde_json::json!({
                "itemId": "item-4",
                "threadId": thread,
                "turnId": "turn-4",
                "grantRoot": "/tmp/grant/root",
            }),
        )
        .await;
    let approvals = wait_for_approvals(&connection, Some(&session(&thread)), 1).await;
    assert_eq!(approvals[0].reason, "/tmp/grant/root");
}

#[tokio::test]
async fn question_round_trip_writes_answers_and_validates_options() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let call = server
        .request_user_input(&thread, "turn-3", "item-3", "q1", true)
        .await;
    let questions = wait_for_questions(&connection, Some(&session(&thread)), 1).await;
    let request = questions[0].clone();
    assert_eq!(request.prompt, "Confirm: Proceed with the plan?");
    assert_eq!(
        request
            .options
            .iter()
            .map(|option| option.label.as_str())
            .collect::<Vec<_>>(),
        vec!["Yes", "No"]
    );
    assert!(request.allows_free_text);
    assert_eq!(request.turn, Some(NativeTurnId("turn-3".into())));

    let invalid = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["Maybe".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        invalid,
        ExecutionOutcome::Rejected {
            code: RejectCode::InvalidRequest,
            ..
        }
    ));
    assert_eq!(connection.questions(None).await.unwrap().len(), 1);

    let outcome = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: Some("extra detail".into()),
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Confirmed(receipt) if receipt.native_receipt.starts_with("question:")
    ));
    let response = call.response().await;
    assert_eq!(response["answers"]["q1"]["answers"][0], "Yes");
    assert_eq!(response["answers"]["q1"]["answers"][1], "extra detail");

    let duplicate = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        duplicate,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn approval_and_question_expiry_is_enforced_at_resolution() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter =
        external_adapter_with_ttl(&store, &server.socket, &binary, Duration::from_millis(20));
    let connection = attach_connection(&adapter, &server.socket).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let _approval_call = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let approval = wait_for_approvals(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    let _question_call = server
        .request_user_input(&thread, "turn-1", "item-1", "q1", false)
        .await;
    let question = wait_for_questions(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    tokio::time::sleep(Duration::from_millis(60)).await;

    let expired = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        expired,
        ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            ..
        }
    ));
    let expired = connection
        .answer_question(
            &question,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        expired,
        ExecutionOutcome::Rejected {
            code: RejectCode::Expired,
            ..
        }
    ));
    assert!(connection.approvals(None).await.unwrap().is_empty());
    assert!(connection.questions(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn native_resolution_makes_pending_requests_unusable() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let call = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let approval = wait_for_approvals(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    server.resolve_pending_request(call.id).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(connection.approvals(None).await.unwrap().is_empty());
    let resolved = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        resolved,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));

    let call = server
        .request_user_input(&thread, "turn-1", "item-1", "q1", false)
        .await;
    let question = wait_for_questions(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    server.resolve_pending_request(call.id).await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert!(connection.questions(None).await.unwrap().is_empty());
    let resolved = connection
        .answer_question(
            &question,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        resolved,
        ExecutionOutcome::Rejected {
            code: RejectCode::Conflict,
            ..
        }
    ));
}

#[tokio::test]
async fn lost_approval_and_question_writes_report_unknown_outcomes() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let _approval_call = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let approval = wait_for_approvals(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    let _question_call = server
        .request_user_input(&thread, "turn-1", "item-1", "q1", false)
        .await;
    let question = wait_for_questions(&connection, Some(&session(&thread)), 1)
        .await
        .remove(0);
    server.force_disconnect().await;
    tokio::time::sleep(Duration::from_millis(200)).await;

    // The transport cleanup retires pending requests; writing to them is a
    // stale-target rejection rather than an unproved outcome.
    let outcome = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
    let retry = connection
        .resolve_approval(&approval, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(
        retry,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));

    let outcome = connection
        .answer_question(
            &question,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        outcome,
        ExecutionOutcome::Rejected {
            code: RejectCode::StaleTarget,
            ..
        }
    ));
}

#[tokio::test]
async fn malformed_and_unknown_server_requests_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    connection.list_sessions(None).await.unwrap();

    let _ = server
        .request_raw(
            "item/commandExecution/requestApproval",
            serde_json::json!({"threadId": 5}),
        )
        .await;
    let _ = server
        .request_raw(
            "item/fileChange/requestApproval",
            serde_json::json!({"threadId": 5}),
        )
        .await;
    let _ = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({"threadId": thread, "questions": 5}),
        )
        .await;
    let _ = server
        .request_raw("some/unsupported/request", serde_json::json!({}))
        .await;
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(connection.approvals(None).await.unwrap().is_empty());
    assert!(connection.questions(None).await.unwrap().is_empty());
}

#[tokio::test]
async fn multiple_questions_and_default_header_are_mapped() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let _ = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "itemId": "item-9",
                "threadId": thread,
                "turnId": "turn-9",
                "questions": [
                    {"id": "q1", "header": "", "question": "First?"},
                    {"id": "q2", "header": "Second", "question": "Second?", "options": null},
                ],
            }),
        )
        .await;
    let questions = wait_for_questions(&connection, Some(&session(&thread)), 2).await;
    let prompts = questions
        .iter()
        .map(|request| request.prompt.as_str())
        .collect::<Vec<_>>();
    assert!(prompts.contains(&"First?"));
    assert!(prompts.contains(&"Second: Second?"));
    assert!(questions
        .iter()
        .all(|request| request.options.is_empty() && !request.allows_free_text));
}

// ---------------------------------------------------------------------------
// History fallback and native error mapping.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn history_falls_back_to_thread_read_when_turns_list_is_unavailable() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_turns("/tmp/project", 3).await;
    for _ in 0..3 {
        store
            .override_method(
                "thread/turns/list",
                Override::Error(
                    -32600,
                    "thread/turns/list requires experimentalApi capability".into(),
                ),
            )
            .await;
    }

    let first = connection
        .read_history(&session(&thread), None, 2)
        .await
        .unwrap();
    assert!(!first.complete);
    assert_eq!(first.messages.len(), 2);
    let head = first.head_cursor.clone().expect("fallback head cursor");
    assert!(head.0.starts_with("codex-item:"));
    let cursor = first.next_cursor.clone().expect("fallback cursor");
    assert!(cursor.0.starts_with("codex-before:"));

    let second = connection
        .read_history_at(&session(&thread), Some(cursor), Some(head.clone()), 2)
        .await
        .unwrap();
    assert!(!second.complete);
    assert_eq!(second.head_cursor, Some(head.clone()));
    assert_eq!(second.messages.len(), 2);
    let cursor = second.next_cursor.clone().expect("second fallback cursor");
    assert!(cursor.0.starts_with("codex-before:"));

    let third = connection
        .read_history_at(&session(&thread), Some(cursor), Some(head.clone()), 2)
        .await
        .unwrap();
    assert!(third.complete);
    assert_eq!(third.head_cursor, Some(head));
    assert!(third.next_cursor.is_none());
    assert_eq!(third.messages.len(), 2);
}

/// The `thread/read` fallback must project the same committed history as the
/// paged `thread/turns/list` path: an in-progress turn is not committed history
/// yet and must not be advertised while the agent is still running.
#[tokio::test]
async fn history_fallback_keeps_an_in_progress_turn_out_of_committed_history() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let active_turn = server.terminal_turn(&thread, "active prompt").await;
    store
        .override_method(
            "thread/turns/list",
            Override::Error(
                -32600,
                "thread/turns/list requires experimentalApi capability".into(),
            ),
        )
        .await;

    let page = connection
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    let texts: Vec<_> = page.messages.iter().map(|message| &message.text).collect();
    assert!(
        page.messages
            .iter()
            .all(|message| !message.text.contains("active prompt")),
        "in-progress turn {active_turn} leaked into fallback history: {texts:?}"
    );
    assert!(page.messages.iter().any(|message| message.text == "seed"));
    assert!(page
        .messages
        .iter()
        .any(|message| message.text.contains("answer to seed")));
}

#[tokio::test]
async fn history_and_inventory_native_errors_map_to_typed_failures() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    store
        .override_method(
            "thread/list",
            Override::Error(-32600, "thread/list requires experimentalApi".into()),
        )
        .await;
    assert!(matches!(
        connection.list_sessions(None).await,
        Err(whalerein_hub_codex::AdapterError::Unsupported)
    ));
    store
        .override_method(
            "thread/list",
            Override::Error(-32600, "no such thread".into()),
        )
        .await;
    assert!(matches!(
        connection.list_sessions(None).await,
        Err(whalerein_hub_codex::AdapterError::Protocol(detail)) if detail == "no such thread"
    ));
    store
        .override_method(
            "thread/list",
            Override::Result(serde_json::json!({"data": 5})),
        )
        .await;
    assert!(matches!(
        connection.list_sessions(None).await,
        Err(whalerein_hub_codex::AdapterError::Protocol(_))
    ));

    store
        .override_method(
            "thread/turns/list",
            Override::Error(-32600, "unexpected internal failure".into()),
        )
        .await;
    assert!(matches!(
        connection
            .read_history(&session(&thread), None, 10)
            .await,
        Err(whalerein_hub_codex::AdapterError::Protocol(detail)) if detail.contains("unexpected internal failure")
    ));
    store
        .override_method(
            "thread/turns/list",
            Override::Result(serde_json::json!({"data": "not-a-page"})),
        )
        .await;
    assert!(matches!(
        connection.read_history(&session(&thread), None, 10).await,
        Err(whalerein_hub_codex::AdapterError::Protocol(_))
    ));
}

#[tokio::test]
async fn create_session_rejects_empty_ids_and_native_failures() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    store
        .override_method(
            "thread/start",
            Override::Result(serde_json::json!({"thread": {"id": ""}, "model": ""})),
        )
        .await;
    let error = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-1".into(),
            preferred_session: None,
            cwd: None,
            workspace: None,
            preset: Some("careful".into()),
        })
        .await
        .unwrap_err();
    assert!(format!("{error}").contains("no thread id"));

    store
        .override_method(
            "thread/start",
            Override::Error(-32600, "invalid request parameters".into()),
        )
        .await;
    let error = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-2".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: None,
            preset: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, whalerein_hub_codex::AdapterError::Rejected(RejectCode::InvalidRequest)),
        "a native thread/start rejection is a definite invalid-request failure, not an uncertain create: {error:?}"
    );

    // An error whose wording proves no rejection class stays uncertain so a
    // possibly-applied creation is never reported as definitely rejected.
    store
        .override_method(
            "thread/start",
            Override::Error(-32000, "native exploded".into()),
        )
        .await;
    let error = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-3".into(),
            preferred_session: None,
            cwd: None,
            workspace: None,
            preset: None,
        })
        .await
        .unwrap_err();
    assert!(
        matches!(error, whalerein_hub_codex::AdapterError::Protocol(_)),
        "an unclassified native failure must stay uncertain: {error:?}"
    );
}

// ---------------------------------------------------------------------------
// Create, read/write layering and busy turns.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn create_session_rejects_workspace_and_preferred_session_without_dispatch() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    store.clear_log().await;

    // The pinned schema has no workspace concept: a non-empty workspace is
    // rejected before any native call instead of being silently dropped.
    let workspace = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-workspace".into(),
            preferred_session: None,
            cwd: Some("/tmp/project".into()),
            workspace: Some("ws-1".into()),
            preset: None,
        })
        .await;
    assert!(matches!(
        workspace,
        Err(whalerein_hub_codex::AdapterError::Rejected(
            RejectCode::Unsupported
        ))
    ));
    assert!(
        !store
            .log_entries()
            .await
            .iter()
            .any(|entry| entry == "thread/start"),
        "a rejected workspace must not dispatch a thread/start"
    );

    let preferred = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-preferred".into(),
            preferred_session: Some(session("thr-existing")),
            cwd: None,
            workspace: None,
            preset: None,
        })
        .await;
    assert!(matches!(
        preferred,
        Err(whalerein_hub_codex::AdapterError::Unsupported)
    ));
    assert!(
        !store
            .log_entries()
            .await
            .iter()
            .any(|entry| entry == "thread/start"),
        "a preferred session must not dispatch a thread/start"
    );

    // A blank workspace counts as absent, and the cwd is forwarded as
    // thread/start.cwd.
    let created = connection
        .create_session(whalerein_hub::CreateRequest {
            request_id: "create-cwd".into(),
            preferred_session: None,
            cwd: Some("/work/project".into()),
            workspace: Some("   ".into()),
            preset: None,
        })
        .await
        .expect("a blank workspace is treated as absent");
    let thread = store
        .thread(&created.native_id.0)
        .await
        .expect("the created thread exists");
    assert_eq!(thread.cwd, "/work/project");
    assert!(store
        .log_entries()
        .await
        .iter()
        .any(|entry| entry == "thread/start"));
}

#[tokio::test]
async fn reads_never_resume_but_writes_resume_before_dispatching() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let target = session(&thread);

    // Inventory and committed history are pure reads: neither may take the
    // thread over with `thread/resume`, which would race another Codex client.
    connection.list_sessions(None).await.unwrap();
    connection.read_history(&target, None, 50).await.unwrap();
    let reads = store.log_entries().await;
    assert!(reads.iter().any(|entry| entry == "thread/turns/list"));
    assert!(
        !reads.iter().any(|entry| entry == "thread/resume"),
        "listing and reading history must never resume the thread: {reads:?}"
    );

    // Send loads the thread, then dispatches turn/start.
    store.clear_log().await;
    let sent = connection
        .execute(NativeCommand::Send {
            request_id: "layered-send".into(),
            session: target.clone(),
            input: TurnInput::Text("hello".into()),
        })
        .await
        .unwrap();
    assert!(matches!(sent, ExecutionOutcome::Confirmed(_)));
    assert_order(&store.log_entries().await, "thread/resume", "turn/start");

    // Interrupt on a fresh connection must load the thread first.
    let interrupt_connection = attach_connection(&adapter, &server.socket).await;
    store.clear_log().await;
    let _ = interrupt_connection
        .execute(NativeCommand::Interrupt {
            session: target.clone(),
            turn: Some(NativeTurnId("turn-x".into())),
        })
        .await
        .unwrap();
    assert_order(
        &store.log_entries().await,
        "thread/resume",
        "turn/interrupt",
    );

    // SetModel reads the catalog, loads the thread, then applies the selection
    // with a second selection-bearing thread/resume.
    let model_connection = attach_connection(&adapter, &server.socket).await;
    store.clear_log().await;
    let selected = model_connection
        .execute(NativeCommand::SetModel {
            session: target.clone(),
            model: "model-b".into(),
            effort: None,
        })
        .await
        .unwrap();
    assert!(matches!(
        selected,
        ExecutionOutcome::Confirmed(receipt) if receipt.native_receipt == "model-b"
    ));
    let log = store.log_entries().await;
    let resumes: Vec<usize> = log
        .iter()
        .enumerate()
        .filter(|(_, entry)| entry.as_str() == "thread/resume")
        .map(|(index, _)| index)
        .collect();
    assert_eq!(
        resumes.len(),
        2,
        "ensure_thread resume plus the selection resume: {log:?}"
    );
    let catalog = position(&log, "model/list").expect("catalog read");
    assert!(
        catalog < resumes[0],
        "the catalog read precedes the resume: {log:?}"
    );

    // Fork loads the thread, then dispatches thread/fork.
    let fork_connection = attach_connection(&adapter, &server.socket).await;
    store.clear_log().await;
    let forked = fork_connection
        .execute(NativeCommand::Fork {
            session: target,
            from_turn: None,
        })
        .await
        .unwrap();
    assert!(
        matches!(forked, ExecutionOutcome::Confirmed(_)),
        "{forked:?}"
    );
    assert_order(&store.log_entries().await, "thread/resume", "thread/fork");
}

#[tokio::test]
async fn send_reports_busy_while_the_cached_thread_has_an_active_turn() {
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    store.auto_complete.store(false, Ordering::SeqCst);
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let target = session(&thread);

    let first = connection
        .execute(NativeCommand::Send {
            request_id: "busy-1".into(),
            session: target.clone(),
            input: TurnInput::Text("first".into()),
        })
        .await
        .unwrap();
    assert!(matches!(first, ExecutionOutcome::Confirmed(_)), "{first:?}");

    let second = connection
        .execute(NativeCommand::Send {
            request_id: "busy-2".into(),
            session: target,
            input: TurnInput::Text("second".into()),
        })
        .await
        .unwrap();
    assert!(
        matches!(
            second,
            ExecutionOutcome::Rejected {
                code: RejectCode::Busy,
                ..
            }
        ),
        "a second turn on a running thread must report Busy: {second:?}"
    );
    assert_eq!(
        store
            .log_entries()
            .await
            .iter()
            .filter(|entry| *entry == "turn/start")
            .count(),
        1,
        "the busy send must not dispatch a second turn/start"
    );
    let active = store
        .thread(&thread)
        .await
        .unwrap()
        .turns
        .iter()
        .filter(|turn| turn.status == "inProgress")
        .count();
    assert_eq!(active, 1);
}

#[tokio::test]
async fn a_native_already_active_turn_rejection_maps_to_busy() {
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    // Simulate the resume -> turn/start race: the persisted store already owns
    // a turn while the resume snapshot this connection observes reports an idle
    // thread, so only the server's "turn already active" wording can classify
    // the outcome.
    {
        let mut threads = store.threads.lock().await;
        let entry = threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .expect("seeded thread");
        entry.active_turn = Some("turn-raced".into());
        entry.status = "idle".into();
    }
    store.reject_second_turn.store(true, Ordering::SeqCst);

    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "busy-native".into(),
            session: session(&thread),
            input: TurnInput::Text("raced".into()),
        })
        .await
        .unwrap();
    assert!(
        matches!(
            outcome,
            ExecutionOutcome::Rejected {
                code: RejectCode::Busy,
                ..
            }
        ),
        "native 'turn already active' must map to Busy: {outcome:?}"
    );
    let stored = store.thread(&thread).await.expect("thread");
    assert_eq!(
        stored.turns.len(),
        1,
        "a rejected second turn/start must not create a turn"
    );
    assert_eq!(stored.active_turn.as_deref(), Some("turn-raced"));
    assert_eq!(
        store
            .log_entries()
            .await
            .iter()
            .filter(|entry| *entry == "turn/start")
            .count(),
        1,
        "the rejected turn/start is attempted exactly once"
    );
}

#[tokio::test]
async fn live_text_delta_settles_into_exactly_one_committed_message() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let target = session(&thread);
    let mut watch = connection
        .watch(
            &target,
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .expect("open conversation watch");

    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "live-text".into(),
            session: target.clone(),
            input: TurnInput::Text("hello live".into()),
        })
        .await
        .unwrap();
    let ExecutionOutcome::Confirmed(receipt) = outcome else {
        panic!("send was rejected: {outcome:?}");
    };
    let turn_id = receipt.native_receipt;

    // Collect through the authoritative end of the run.
    let mut events = Vec::new();
    for _ in 0..100 {
        let event = tokio::time::timeout(Duration::from_secs(3), watch.events.recv())
            .await
            .expect("live event timed out")
            .expect("watch stream closed");
        let finished = matches!(
            &event,
            SourceEvent::RunPhaseChanged { session, running: false } if *session == target
        );
        events.push(event);
        if finished {
            break;
        }
    }

    let delta = events
        .iter()
        .find_map(|event| match event {
            SourceEvent::Live {
                session,
                attempt,
                update: LiveUpdate::Delta { block_id, text, .. },
            } if *session == target => Some((attempt.clone(), block_id.clone(), text.clone())),
            _ => None,
        })
        .expect("a provisional text delta");
    assert_eq!(delta.0, turn_id, "the delta names the accepted turn");
    assert_eq!(delta.2, "streaming ");
    let block_id = delta.1;

    // The committed assistant message carries the live attempt exactly once,
    // keyed by the same item id as the streamed block.
    let committed: Vec<_> = events
        .iter()
        .flat_map(|event| match event {
            SourceEvent::HistoryBatch {
                session, messages, ..
            } if *session == target => messages
                .iter()
                .filter(|message| message.role == "assistant" && message.message_id == block_id)
                .collect::<Vec<_>>(),
            _ => Vec::new(),
        })
        .collect();
    assert_eq!(
        committed.len(),
        1,
        "the committed assistant message must be published exactly once: {events:?}"
    );
    let message = committed[0];
    assert_eq!(message.origin_attempt.as_deref(), Some(turn_id.as_str()));
    assert_eq!(message.text, format!("reply {turn_id}"));

    // Ignoring unrelated SessionUpserted / earlier lifecycle events, the
    // relevant order is delta, committed message, ended, run phase closed.
    let relevant: Vec<&SourceEvent> = events
        .iter()
        .filter(|event| match event {
            SourceEvent::Live {
                session,
                update: LiveUpdate::Delta { .. },
                ..
            } => *session == target,
            SourceEvent::Live {
                session,
                update: LiveUpdate::Ended { .. },
                ..
            } => *session == target,
            SourceEvent::RunPhaseChanged {
                session,
                running: false,
            } => *session == target,
            SourceEvent::HistoryBatch {
                session, messages, ..
            } => {
                *session == target
                    && messages.iter().any(|message| {
                        message.role == "assistant" && message.message_id == block_id
                    })
            }
            _ => false,
        })
        .collect();
    assert_eq!(
        relevant.len(),
        4,
        "delta, one committed message, ended, then run phase closed: {events:?}"
    );
    assert!(matches!(
        relevant[0],
        SourceEvent::Live {
            update: LiveUpdate::Delta { .. },
            ..
        }
    ));
    assert!(matches!(relevant[1], SourceEvent::HistoryBatch { .. }));
    assert!(matches!(
        relevant[2],
        SourceEvent::Live {
            update: LiveUpdate::Ended {
                committed: true,
                ..
            },
            ..
        }
    ));
    assert!(matches!(
        relevant[3],
        SourceEvent::RunPhaseChanged { running: false, .. }
    ));
}

// ---------------------------------------------------------------------------
// Notifications.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn thread_notifications_update_cached_metadata() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    connection.list_sessions(None).await.unwrap();
    // A real thread introduced only through the notification (not the earlier
    // inventory pass): resume reports "no rollout" until its first message.
    let fresh_thread = store.seed_empty_thread("/tmp/project").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();

    server
        .notify(serde_json::json!({
            "method": "thread/name/updated",
            "params": {"threadId": thread, "threadName": "Renamed thread"},
        }))
        .await;
    let event = next_event(&mut watch).await;
    match event {
        SourceEvent::SessionUpserted(summary) => assert_eq!(summary.title, "Renamed thread"),
        other => panic!("unexpected {other:?}"),
    }

    server
        .notify(serde_json::json!({
            "method": "thread/status/changed",
            "params": {"threadId": thread, "status": {"type": "active", "activeFlags": []}},
        }))
        .await;
    assert!(matches!(
        next_event(&mut watch).await,
        SourceEvent::SessionUpserted(_)
    ));
    let state = connection.read_state(&session(&thread)).await.unwrap();
    assert_eq!(state.phase, "active");

    server
        .notify(serde_json::json!({
            "method": "thread/status/changed",
            "params": {"threadId": thread, "status": {"type": "idle"}},
        }))
        .await;
    assert!(matches!(
        next_event(&mut watch).await,
        SourceEvent::SessionUpserted(_)
    ));
    assert_eq!(
        connection
            .read_state(&session(&thread))
            .await
            .unwrap()
            .phase,
        "idle"
    );

    // Older releases carried the same notification as `name`; the legacy
    // spelling must keep updating the live title for pinned 0.130 servers.
    server
        .notify(serde_json::json!({
            "method": "thread/name/updated",
            "params": {"threadId": thread, "name": "Legacy renamed thread"},
        }))
        .await;
    match next_event(&mut watch).await {
        SourceEvent::SessionUpserted(summary) => {
            assert_eq!(summary.title, "Legacy renamed thread")
        }
        other => panic!("unexpected {other:?}"),
    }

    // Notifications about an uncached thread are dropped without publishing.
    server
        .notify(serde_json::json!({
            "method": "thread/name/updated",
            "params": {"threadId": "thr-unknown", "threadName": "ignored"},
        }))
        .await;
    server
        .notify(serde_json::json!({
            "method": "thread/status/changed",
            "params": {"threadId": "thr-unknown", "status": {"type": "idle"}},
        }))
        .await;
    // A thread/started notification introduces a new uncached session, but a
    // watch scoped to another session does not receive it.
    server
        .notify(serde_json::json!({
            "method": "thread/started",
            "params": {"thread": {"id": fresh_thread, "preview": "new", "updatedAt": 1}},
        }))
        .await;
    let mut fresh_watch = connection
        .watch(
            &session(&fresh_thread),
            Interests {
                conversation: false,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();
    server
        .notify(serde_json::json!({
            "method": "thread/started",
            "params": {"thread": {"id": fresh_thread, "preview": "new", "updatedAt": 1}},
        }))
        .await;
    match next_event(&mut fresh_watch).await {
        SourceEvent::SessionUpserted(summary) => {
            assert_eq!(summary.native_id, session(&fresh_thread))
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn error_and_protocol_notifications_publish_scoped_gaps() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();

    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {"threadId": thread, "message": "native failure"},
        }))
        .await;
    match next_event(&mut watch).await {
        SourceEvent::HistoryBatch { messages, .. } => {
            assert_eq!(messages[0].role, "notice");
            assert!(matches!(
                &messages[0].blocks[0],
                whalerein_hub::HistoryBlock::Notice(notice)
                    if notice.category == whalerein_hub::NoticeCategory::Omission
                        && notice.state == whalerein_hub::NoticeState::Failed
                        && notice
                            .summary
                            .as_deref()
                            .is_some_and(|summary| summary.contains("native failure"))
            ));
        }
        other => panic!("unexpected {other:?}"),
    }

    server
        .notify(serde_json::json!({"method": "error", "params": {}}))
        .await;
    match next_event(&mut watch).await {
        SourceEvent::Gap { scope, reason } => {
            assert_eq!(scope, "codex");
            assert_eq!(reason, "native error");
        }
        other => panic!("unexpected {other:?}"),
    }

    server
        .notify(serde_json::json!({"method": "error", "params": 7}))
        .await;
    assert!(matches!(
        next_event(&mut watch).await,
        SourceEvent::Gap { reason, .. } if reason == "native error"
    ));

    server
        .notify(serde_json::json!({
            "method": "__protocol/error",
            "params": {"detail": "bad frame"},
        }))
        .await;
    assert!(matches!(
        next_event(&mut watch).await,
        SourceEvent::Gap { reason, .. } if reason == "bad frame"
    ));
    server
        .notify(serde_json::json!({"method": "__protocol/error", "params": {}}))
        .await;
    assert!(matches!(
        next_event(&mut watch).await,
        SourceEvent::Gap { reason, .. } if reason == "protocol error"
    ));
}

#[tokio::test]
async fn retryable_error_notification_does_not_commit_a_failed_notice() {
    use whalerein_hub::types::{HistoryBlock, NoticeCategory, NoticeState};

    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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

    let turn = server.terminal_turn(&thread, "retry prompt").await;
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "error": {"message": "stream disconnected", "codexErrorInfo": "streamDisconnected"},
                "willRetry": true,
            },
        }))
        .await;
    server.complete_turn(&thread, &turn, "final answer").await;

    let mut notices = Vec::new();
    let mut answered = false;
    loop {
        match next_event(&mut watch).await {
            SourceEvent::HistoryBatch { messages, .. } => {
                for message in messages {
                    if message.role == "notice" {
                        if let Some(HistoryBlock::Notice(notice)) = message.blocks.first() {
                            notices.push((notice.category, notice.state, notice.summary.clone()));
                        }
                    }
                    if message.role == "assistant" && message.text == "final answer" {
                        answered = true;
                    }
                }
            }
            SourceEvent::RunPhaseChanged { running: false, .. } => break,
            _ => {}
        }
    }
    assert!(answered, "the retried turn must still deliver its answer");
    assert!(
        !notices.iter().any(|(category, state, _)| {
            *category == NoticeCategory::Omission && *state == NoticeState::Failed
        }),
        "a retryable error must not commit a Failed/Omission notice that survives the successful retry: {notices:?}"
    );
}

#[tokio::test]
async fn terminal_error_notification_reports_a_bounded_native_message() {
    use whalerein_hub::types::{NoticeCategory, NoticeState};

    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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

    // Current `codex-cli 0.180` schema: the message is nested under `error`.
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {
                "threadId": thread,
                "turnId": "turn-terminal",
                "error": {"message": "rate limit exceeded\nretry later please"},
                "willRetry": false,
            },
        }))
        .await;
    let notice = next_notice(&mut watch).await;
    assert_eq!(notice.category, NoticeCategory::Omission);
    assert_eq!(notice.state, NoticeState::Failed);
    let summary = notice.summary.expect("terminal error summary");
    assert!(
        summary.contains("rate limit exceeded") && summary.contains("retry later please"),
        "the terminal notice must carry the native error message: {summary:?}"
    );
    assert!(
        !summary.chars().any(char::is_control),
        "the native message must be sanitized into one line: {summary:?}"
    );

    // A huge, multi-line native message is bounded and marked as truncated.
    let huge = format!("provider failed\t\x1b[31mhard\n{}", "z".repeat(4096));
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {
                "threadId": thread,
                "turnId": "turn-terminal",
                "error": {"message": huge},
                "willRetry": false,
            },
        }))
        .await;
    let notice = next_notice(&mut watch).await;
    assert_eq!(notice.state, NoticeState::Failed);
    let summary = notice.summary.expect("terminal error summary");
    assert!(
        summary.len() <= 512,
        "terminal notice summary must stay bounded, got {} bytes",
        summary.len()
    );
    assert!(
        summary.contains("provider failed") && summary.ends_with('…'),
        "a truncated native message must keep its head and a truncation marker: {summary:?}"
    );
    assert!(!summary.chars().any(char::is_control));
    assert!(
        summary.matches('z').count() <= 480,
        "the bounded notice must not carry the full multi-kilobyte detail: {} z bytes",
        summary.matches('z').count()
    );
}

#[tokio::test]
async fn retryable_error_is_suppressed_but_a_following_terminal_error_is_reported() {
    use whalerein_hub::types::{HistoryBlock, NoticeCategory, NoticeState};

    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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

    let turn = server.terminal_turn(&thread, "retry prompt").await;
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "error": {"message": "stream disconnected"},
                "willRetry": true,
            },
        }))
        .await;
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {
                "threadId": thread,
                "turnId": turn,
                "error": {"message": "rate limit persists"},
                "willRetry": false,
            },
        }))
        .await;

    let mut notices = Vec::new();
    for _ in 0..16 {
        if let SourceEvent::HistoryBatch { messages, .. } = next_event(&mut watch).await {
            for message in messages {
                if let Some(HistoryBlock::Notice(notice)) = message.blocks.first() {
                    notices.push((
                        notice.category,
                        notice.state,
                        notice.summary.clone().unwrap_or_default(),
                    ));
                }
            }
            if !notices.is_empty() {
                break;
            }
        }
    }
    assert_eq!(
        notices.len(),
        1,
        "only the terminal error may commit a notice: {notices:?}"
    );
    assert_eq!(notices[0].0, NoticeCategory::Omission);
    assert_eq!(notices[0].1, NoticeState::Failed);
    assert!(
        notices[0].2.contains("rate limit persists"),
        "the terminal notice must carry the final native message: {notices:?}"
    );
}

#[tokio::test]
async fn turn_and_item_notifications_publish_committed_history_once() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    connection.list_sessions(None).await.unwrap();
    let mut watch = connection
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
        .notify(serde_json::json!({
            "method": "turn/completed",
            "params": {
                "threadId": thread,
                "turn": {
                    "id": "turn-9",
                    "status": "completed",
                    "items": [
                        {"type": "userMessage", "id": "u9", "content": [{"type": "text", "text": "question"}]},
                        {"type": "reasoning", "id": "r9", "summary": []},
                        {"type": "plan", "id": "p9", "text": "plan text"},
                    ],
                },
            },
        }))
        .await;
    let mut texts = Vec::new();
    while texts.len() < 2 {
        if let SourceEvent::HistoryBatch { messages, .. } = next_event(&mut watch).await {
            texts.extend(messages.into_iter().map(|message| message.text));
        }
    }
    assert!(texts.iter().any(|text| text == "question"));
    assert!(texts.iter().any(|text| text == "plan text"));
    // The turn completion also republishes the cached summary; drain it.
    while watch.events.try_recv().is_ok() {}

    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": "turn-9", "item": {"type": "unknownItem", "id": "x"}},
        }))
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.events.recv())
            .await
            .is_err()
    );

    let message = serde_json::json!({
        "method": "item/completed",
        "params": {"threadId": thread, "turnId": "turn-9", "item": {"type": "agentMessage", "id": "a9", "text": "answer"}},
    });
    server.notify(message.clone()).await;
    match next_event(&mut watch).await {
        SourceEvent::HistoryBatch { messages, .. } => assert_eq!(messages[0].text, "answer"),
        other => panic!("unexpected {other:?}"),
    }
    // The same item is never emitted twice.
    server.notify(message).await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.events.recv())
            .await
            .is_err()
    );

    server
        .notify(serde_json::json!({
            "method": "item/started",
            "params": {"threadId": thread, "turnId": "turn-10", "item": {"type": "agentMessage", "id": "a10"}},
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        connection.read_state(&session(&thread)).await.unwrap().turn,
        Some(NativeTurnId("turn-10".into()))
    );
    server
        .notify(serde_json::json!({
            "method": "turn/started",
            "params": {"threadId": thread, "turn": {"id": "turn-11", "status": "inProgress"}},
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
    assert_eq!(
        connection.read_state(&session(&thread)).await.unwrap().turn,
        Some(NativeTurnId("turn-11".into()))
    );
}

#[tokio::test]
async fn deltas_are_published_as_live_text_not_history() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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
    for index in 0..300 {
        server
            .notify(serde_json::json!({
                "method": "agentMessage/delta",
                "params": {"threadId": thread, "turnId": "turn", "itemId": "item", "delta": index.to_string()},
            }))
            .await;
    }
    let event = tokio::time::timeout(Duration::from_millis(500), watch.events.recv())
        .await
        .unwrap()
        .unwrap();
    assert!(matches!(
        &event,
        SourceEvent::Live {
            update: whalerein_hub::LiveUpdate::Delta { block_id, kind: whalerein_hub::LiveBlockKind::Text, text },
            ..
        } if block_id == "item" && text == "0"
    ));
}

#[tokio::test]
async fn resolution_notifications_without_pending_requests_are_ignored() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();
    server
        .notify(serde_json::json!({
            "method": "serverRequest/resolved",
            "params": {"requestId": 999, "threadId": thread},
        }))
        .await;
    server
        .notify(serde_json::json!({
            "method": "serverRequest/resolved",
            "params": {"requestId": null},
        }))
        .await;
    server
        .notify(serde_json::json!({
            "method": "serverRequest/resolved",
            "params": {},
        }))
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(150), watch.events.recv())
            .await
            .is_err()
    );
}

#[tokio::test]
async fn native_server_request_resolved_emits_real_approval_and_question_native_ids() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();

    let approval_call = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let approval_event = next_event(&mut watch).await;
    let approval_native_id = match approval_event {
        SourceEvent::ApprovalRequested(req) => req.native_id,
        other => panic!("expected ApprovalRequested, got {other:?}"),
    };
    server.resolve_pending_request(approval_call.id).await;
    let resolved_approval = next_event(&mut watch).await;
    assert_eq!(
        resolved_approval,
        SourceEvent::ApprovalResolved {
            native_id: approval_native_id,
        }
    );

    let question_call = server
        .request_user_input(&thread, "turn-1", "item-2", "q1", false)
        .await;
    let question_event = next_event(&mut watch).await;
    let question_native_id = match question_event {
        SourceEvent::QuestionRequested(req) => req.native_id,
        other => panic!("expected QuestionRequested, got {other:?}"),
    };
    server.resolve_pending_request(question_call.id).await;
    let resolved_question = next_event(&mut watch).await;
    assert_eq!(
        resolved_question,
        SourceEvent::QuestionResolved {
            native_id: question_native_id,
        }
    );
}

#[tokio::test]
async fn pending_native_confirmation_is_projected_into_session_summaries() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    let approval = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    wait_for_approvals(&connection, None, 1).await;
    let page = connection.list_sessions(None).await.unwrap();
    let summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id.0 == thread)
        .expect("pending approval thread is listed");
    assert!(
        summary.needs_confirmation,
        "an unresolved command approval must keep the inventory summary awaiting confirmation"
    );

    server.resolve_pending_request(approval.id).await;
    for _ in 0..300 {
        if connection.approvals(None).await.unwrap().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(connection.approvals(None).await.unwrap().is_empty());
    let page = connection.list_sessions(None).await.unwrap();
    let summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id.0 == thread)
        .expect("resolved approval thread is still listed");
    assert!(
        !summary.needs_confirmation,
        "a resolved approval must clear the inventory summary"
    );

    let question = server
        .request_user_input(&thread, "turn-1", "item-2", "q1", false)
        .await;
    wait_for_questions(&connection, None, 1).await;
    let page = connection.list_sessions(None).await.unwrap();
    let summary = page
        .sessions
        .iter()
        .find(|summary| summary.native_id.0 == thread)
        .expect("pending question thread is listed");
    assert!(
        summary.needs_confirmation,
        "an unresolved native question must keep the inventory summary awaiting confirmation"
    );
    server.resolve_pending_request(question.id).await;
}

#[tokio::test]
async fn idle_inventory_reconciles_a_stale_cached_active_turn() {
    use std::sync::atomic::Ordering;

    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    store.auto_complete.store(false, Ordering::SeqCst);
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let target = session(&thread);

    let first = connection
        .execute(NativeCommand::Send {
            request_id: "first".into(),
            session: target.clone(),
            input: TurnInput::Text("first".into()),
        })
        .await
        .unwrap();
    assert!(matches!(first, ExecutionOutcome::Confirmed(_)), "{first:?}");

    // The turn ended natively without this connection observing its
    // completion notification. The next authoritative inventory reports the
    // thread idle; the cached active-turn id must not outlive that evidence.
    {
        let mut threads = store.threads.lock().await;
        let entry = threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .expect("seeded thread");
        entry.active_turn = None;
        entry.status = "idle".into();
    }
    let page = connection.list_sessions(None).await.unwrap();
    let listed = page
        .sessions
        .iter()
        .find(|summary| summary.native_id.0 == thread)
        .expect("seeded thread is listed");
    assert!(!listed.running, "inventory reports the thread idle");

    let second = connection
        .execute(NativeCommand::Send {
            request_id: "second".into(),
            session: target,
            input: TurnInput::Text("second".into()),
        })
        .await
        .unwrap();
    assert!(
        matches!(second, ExecutionOutcome::Confirmed(_)),
        "an idle native thread must accept a new turn instead of a stale Busy: {second:?}"
    );
    assert_eq!(
        store
            .log_entries()
            .await
            .iter()
            .filter(|entry| *entry == "turn/start")
            .count(),
        2,
        "the second turn must be dispatched after idle inventory reconciliation"
    );
}

/// `Interests` selects which session-scoped event classes a direct embedder
/// receives. `watch` used to ignore the parameter and forward every event to
/// every watcher, so a conversation-only watcher received native approvals and
/// questions and an approvals-only watcher received conversation history.
#[tokio::test]
async fn watch_honors_requested_interests() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;

    // Conversation-only watcher: approvals and questions for the same thread
    // are published by the connection but must not reach this watcher.
    let mut conversation = connection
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
    let _approval = server
        .request_approval(&thread, "turn-1", "item-1", None)
        .await;
    let _question = server
        .request_user_input(&thread, "turn-1", "item-2", "q1", true)
        .await;
    // Wait until the connection has processed and published both, so any
    // mis-forwarded events are already queued on this watch receiver.
    wait_for_approvals(&connection, Some(&session(&thread)), 1).await;
    wait_for_questions(&connection, Some(&session(&thread)), 1).await;
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "turn-1",
                "item": {"type": "agentMessage", "id": "a-interest-1", "text": "hello"},
            },
        }))
        .await;
    let mut saw_answer = false;
    while !saw_answer {
        match next_event(&mut conversation).await {
            SourceEvent::HistoryBatch { messages, .. }
                if messages.iter().any(|message| message.text == "hello") =>
            {
                saw_answer = true;
            }
            SourceEvent::ApprovalRequested(_) => {
                panic!("a conversation-only watcher must not receive ApprovalRequested")
            }
            SourceEvent::QuestionRequested(_) => {
                panic!("a conversation-only watcher must not receive QuestionRequested")
            }
            _ => {}
        }
    }
    // Drain anything after the answer too: queued approval/question events may
    // trail the conversation batch.
    while let Ok(Some(event)) =
        tokio::time::timeout(Duration::from_millis(250), conversation.events.recv()).await
    {
        assert!(
            !matches!(
                event,
                SourceEvent::ApprovalRequested(_) | SourceEvent::QuestionRequested(_)
            ),
            "a conversation-only watcher must not receive {event:?}"
        );
    }
    drop(conversation);

    // Approvals-only watcher: approval events are delivered, conversation is
    // not even though the same connection commits a new agent message.
    let mut approvals = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: false,
                approvals: true,
            },
        )
        .await
        .unwrap();
    let _second_approval = server
        .request_approval(&thread, "turn-1", "item-3", None)
        .await;
    match next_event(&mut approvals).await {
        SourceEvent::ApprovalRequested(_) => {}
        other => panic!("an approvals watcher must receive ApprovalRequested, got {other:?}"),
    }
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": "turn-1",
                "item": {"type": "agentMessage", "id": "a-interest-2", "text": "unwanted"},
            },
        }))
        .await;
    assert!(
        tokio::time::timeout(Duration::from_millis(300), approvals.events.recv())
            .await
            .is_err(),
        "an approvals-only watcher must not receive conversation history"
    );
}

#[tokio::test]
async fn fork_in_shared_store_marks_forked_session_verified_target() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary),
        codex_home: Some(directory.path().join("local-home")),
        label: "Shared Codex".into(),
        externals: vec![ExternalEndpoint {
            label: "Shared Codex".into(),
            descriptor: format!("unix:{}", server.socket.display()),
            data_root: store.home.clone(),
            store_id: Some("shared-store".into()),
            opt_in: true,
            expected_account: None,
        }],
        allow_unverified_version: false,
        request_timeout: Duration::from_secs(3),
        approval_ttl: Duration::from_secs(300),
        launch_timeout: Duration::from_secs(3),
    });
    let connection = attach_connection(&adapter, &server.socket).await;
    let parent = store.seed_thread("/tmp/project", "seed").await;

    let outcome = connection
        .execute(NativeCommand::Fork {
            session: session(&parent),
            from_turn: None,
        })
        .await
        .unwrap();
    let ExecutionOutcome::Confirmed(receipt) = outcome else {
        panic!("fork should be confirmed");
    };
    let page = connection.list_sessions(None).await.unwrap();
    let forked = page
        .sessions
        .iter()
        .find(|summary| summary.native_id == session(&receipt.native_receipt))
        .expect("forked session should be listed");
    assert!(
        forked.verified_target,
        "forked session in a shared store must be marked verified_target"
    );
}

#[tokio::test]
async fn watch_filters_other_sessions_and_reports_lag() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let watched = store.seed_thread("/tmp/project", "watched").await;
    let other = store.seed_thread("/tmp/project", "other").await;
    let mut watch = connection
        .watch(
            &session(&watched),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();

    server.terminal_turn(&other, "elsewhere").await;
    assert!(
        tokio::time::timeout(Duration::from_millis(200), watch.events.recv())
            .await
            .is_err()
    );

    for index in 0..1500 {
        server
            .notify(serde_json::json!({
                "method": "error",
                "params": {"threadId": watched, "message": format!("burst {index}")},
            }))
            .await;
        // Let the reader/handler/watch tasks run while the consumer is idle,
        // which is what a slow consumer looks like.
        tokio::task::yield_now().await;
    }
    tokio::time::sleep(Duration::from_millis(200)).await;
    let mut saw_lag = false;
    for _ in 0..2_000 {
        if let Ok(event) = tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await {
            let event = event.expect("watch stream");
            if let SourceEvent::Gap { reason, .. } = event {
                if reason.contains("watch skipped") {
                    saw_lag = true;
                    break;
                }
            }
        } else {
            break;
        }
    }
    assert!(saw_lag, "a lagging watch must report a gap");

    drop(watch);
    server
        .notify(serde_json::json!({
            "method": "error",
            "params": {"threadId": watched, "message": "after drop"},
        }))
        .await;
    tokio::time::sleep(Duration::from_millis(50)).await;
}

/// A thread removed after the client discovered it through inventory must read
/// as a definite not-found on state, history and watch. A cached summary is not
/// proof that the native thread still exists; reporting a phantom idle session,
/// an uncertain read, or an empty watch hides the removal.
#[tokio::test]
async fn a_thread_removed_after_listing_is_not_found_on_state_history_and_watch() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    connection.list_sessions(None).await.unwrap();
    store
        .threads
        .lock()
        .await
        .retain(|entry| entry.id != thread);

    let history = connection.read_history(&session(&thread), None, 50).await;
    assert!(
        matches!(
            history,
            Err(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "history for a removed thread must be a definite not-found: {history:?}"
    );
    let state = connection.read_state(&session(&thread)).await;
    assert!(
        matches!(
            state,
            Err(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "state for a removed thread must be a definite not-found, not a phantom idle session: {state:?}"
    );
    let watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .err();
    assert!(
        matches!(
            watch,
            Some(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "watch for a removed thread must be a definite not-found, not an empty observation: {watch:?}"
    );

    // A thread that was already read once is cached as validated; removal must
    // still surface a definite not-found on the next history read and watch
    // instead of an uncertain read / empty observation.
    let read_thread = store.seed_thread("/tmp/project", "already read").await;
    connection.list_sessions(None).await.unwrap();
    connection
        .read_history(&session(&read_thread), None, 50)
        .await
        .unwrap();
    store
        .threads
        .lock()
        .await
        .retain(|entry| entry.id != read_thread);
    let history = connection
        .read_history(&session(&read_thread), None, 50)
        .await;
    assert!(
        matches!(
            history,
            Err(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "history for a previously-read removed thread must be a definite not-found: {history:?}"
    );
    let watch = connection
        .watch(
            &session(&read_thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .err();
    assert!(
        matches!(
            watch,
            Some(whalerein_hub_codex::AdapterError::Rejected(
                RejectCode::NotFound
            ))
        ),
        "watch for a previously-read removed thread must be a definite not-found: {watch:?}"
    );
}

/// A watch is live only if its thread was actually resumed. A failed resume
/// must surface so the Hub can fail and retry instead of holding an inert
/// stream that never receives notifications for the unloaded thread.
#[tokio::test]
async fn watch_propagates_a_thread_resume_failure() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    store
        .override_method(
            "thread/resume",
            Override::Error(-32600, "requires experimentalApi".into()),
        )
        .await;
    let watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await;
    let error = watch.err();
    assert!(
        matches!(error, Some(whalerein_hub_codex::AdapterError::Unsupported)),
        "watch must propagate the resume rejection instead of opening an inert stream: {error:?}"
    );
}

async fn attach_error(
    adapter: &CodexAdapter,
    candidate: &whalerein_hub_codex::AgentCandidate,
) -> whalerein_hub_codex::AdapterError {
    match adapter.attach(candidate).await {
        Ok(_) => panic!("attach unexpectedly succeeded"),
        Err(error) => error,
    }
}

// ---------------------------------------------------------------------------
// Endpoint attach errors.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn unsupported_endpoint_descriptors_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let adapter = CodexAdapter::new(CodexAdapterConfig::default());
    let candidate = whalerein_hub_codex::AgentCandidate {
        product: "codex".into(),
        agent_key: "agent-key".into(),
        profile: "default".into(),
        locator: None,
        display_hint: "unsupported".into(),
        instance_id: None,
        registration_key: "registration".into(),
        label: "unsupported".into(),
        endpoint: whalerein_hub_codex::EndpointRef {
            fingerprint: "fingerprint".into(),
            descriptor: "tcp://127.0.0.1:1".into(),
        },
        store: StoreKind::Isolated,
        install: whalerein_hub_codex::InstallState::Installed,
        live: false,
    };
    let error = attach_error(&adapter, &candidate).await;
    assert!(format!("{error}").contains("not supported"), "{error}");
    let _ = directory;
}

// ---------------------------------------------------------------------------
// Discovery and external attach.
// ---------------------------------------------------------------------------

#[tokio::test]
async fn discovery_reports_the_local_profile_and_configured_externals() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let binary = fake_version_binary(directory.path(), "0.130.0");
    let local_home = directory.path().join("local-home");
    std::fs::create_dir_all(&local_home).unwrap();

    let unix_socket = directory.path().join("live.sock");
    let _unix_listener = tokio::net::UnixListener::bind(&unix_socket).unwrap();
    std::fs::set_permissions(&unix_socket, std::fs::Permissions::from_mode(0o600)).unwrap();
    let stdio_binary = fake_stdio_binary(
        directory.path(),
        "0.130.0",
        Some(("chatgpt", "fixture@example.com")),
    );
    let tcp_listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let tcp_address = tcp_listener.local_addr().unwrap();

    let external = |label: &str, descriptor: String, root: PathBuf| ExternalEndpoint {
        label: label.into(),
        descriptor,
        data_root: root,
        store_id: Some(format!("store-{label}")),
        opt_in: label == "unix",
        expected_account: None,
    };
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary),
        codex_home: Some(local_home),
        label: "Local Codex".into(),
        externals: vec![
            external(
                "unix",
                format!("unix:{}", unix_socket.display()),
                store.home.clone(),
            ),
            external(
                "ws",
                format!("ws://{tcp_address}"),
                directory.path().join("ws"),
            ),
            external(
                "stdio",
                format!("stdio:{}", stdio_binary.display()),
                directory.path().join("stdio"),
            ),
            external(
                "bad",
                "tcp://127.0.0.1:1".into(),
                directory.path().join("bad"),
            ),
        ],
        ..CodexAdapterConfig::default()
    });
    let candidates = adapter.discover().await.unwrap();
    assert_eq!(candidates.len(), 4);
    let local = &candidates[0];
    assert_eq!(local.label, "Local Codex · Local");
    assert_eq!(local.profile, "local");
    assert_eq!(local.endpoint.descriptor, "local-stdio");
    assert_eq!(local.store, StoreKind::Isolated);
    assert_eq!(local.install, whalerein_hub_codex::InstallState::Installed);
    assert!(!local.live, "the local child starts only when attached");
    assert!(!local.agent_key.is_empty());
    assert!(adapter.can_start(local));

    let unix = candidates
        .iter()
        .find(|candidate| candidate.label == "unix")
        .unwrap();
    assert!(unix.live);
    assert_eq!(
        unix.store,
        StoreKind::Shared {
            store_id: "store-unix".into(),
            opt_in: true,
        }
    );
    assert_eq!(unix.install, whalerein_hub_codex::InstallState::Installed);
    assert!(
        !adapter.can_start(unix),
        "an external endpoint is never lazily started"
    );
    let ws = candidates
        .iter()
        .find(|candidate| candidate.label == "ws")
        .unwrap();
    assert!(ws.live);
    assert!(!adapter.can_start(ws));
    let stdio = candidates
        .iter()
        .find(|candidate| candidate.label == "stdio")
        .unwrap();
    assert!(stdio.live);
    assert!(!adapter.can_start(stdio));
    assert!(candidates.iter().all(|candidate| candidate.label != "bad"));
    let _ = tcp_listener;
}

#[tokio::test]
async fn external_candidate_mismatches_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, adapter, _connection) = external_harness(directory.path()).await;
    let candidate = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| {
            candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
        })
        .unwrap();

    let mut wrong_registration = candidate.clone();
    wrong_registration.registration_key = "not-this-endpoint".into();
    let error = attach_error(&adapter, &wrong_registration).await;
    assert!(
        format!("{error}").contains("configured endpoint"),
        "{error}"
    );

    let mut wrong_store = candidate.clone();
    wrong_store.store = StoreKind::Shared {
        store_id: "different".into(),
        opt_in: false,
    };
    let error = attach_error(&adapter, &wrong_store).await;
    assert!(
        format!("{error}").contains("store does not match"),
        "{error}"
    );

    let mut unconfigured = candidate.clone();
    unconfigured.endpoint.descriptor = "unix:/tmp/not-configured.sock".into();
    let error = attach_error(&adapter, &unconfigured).await;
    assert!(
        format!("{error}").contains("not explicitly configured"),
        "{error}"
    );
    let _ = (store, server);
}

#[tokio::test]
async fn external_socket_must_be_user_private() {
    use std::os::unix::fs::PermissionsExt;
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let binary = fake_binary(directory.path());
    let socket = directory.path().join("shared.sock");
    std::fs::write(&socket, b"x").unwrap();
    std::fs::set_permissions(&socket, std::fs::Permissions::from_mode(0o666)).unwrap();
    let adapter = external_adapter_with_home(&store, &socket, &binary, store.home.clone());
    let candidate = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.endpoint.descriptor == format!("unix:{}", socket.display()))
        .unwrap();
    let error = attach_error(&adapter, &candidate).await;
    assert!(format!("{error}").contains("not user-private"), "{error}");
}

fn stdio_adapter(
    directory: &Path,
    binary: PathBuf,
    account: Option<String>,
    allow_unverified: bool,
) -> CodexAdapter {
    let home = directory.join("stdio-home");
    CodexAdapter::new(CodexAdapterConfig {
        binary: Some(fake_binary(directory)),
        codex_home: Some(directory.join("local-stdio-home")),
        label: "Stdio".into(),
        externals: vec![ExternalEndpoint {
            label: "Stdio endpoint".into(),
            descriptor: format!("stdio:{}", binary.display()),
            data_root: home,
            store_id: None,
            opt_in: false,
            expected_account: account,
        }],
        allow_unverified_version: allow_unverified,
        request_timeout: Duration::from_secs(2),
        launch_timeout: Duration::from_secs(2),
        ..CodexAdapterConfig::default()
    })
}

async fn attach_stdio(
    adapter: &CodexAdapter,
) -> Result<whalerein_hub_codex::AttachedInstance, whalerein_hub_codex::AdapterError> {
    let candidate = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| candidate.label == "Stdio endpoint")
        .unwrap();
    adapter.attach(&candidate).await
}

#[tokio::test]
async fn external_stdio_attach_handles_missing_and_working_binaries() {
    let directory = tempfile::tempdir().unwrap();
    let missing = directory.path().join("missing-codex");
    let adapter = stdio_adapter(directory.path(), missing, None, false);
    let error = match attach_stdio(&adapter).await {
        Ok(_) => panic!("missing stdio binary must be rejected"),
        Err(error) => error,
    };
    assert!(format!("{error}").contains("does not exist"), "{error}");

    let binary = fake_stdio_binary(
        directory.path(),
        "0.130.0",
        Some(("chatgpt", "fixture@example.com")),
    );
    let adapter = stdio_adapter(directory.path(), binary.clone(), None, false);
    let attached = attach_stdio(&adapter).await.unwrap();
    assert_eq!(attached.identity.label, "Stdio endpoint");
    assert!(matches!(attached.identity.store, StoreKind::Shared { .. }));
    drop(attached);
}

#[tokio::test]
async fn external_account_pins_match_email_kind_or_are_rejected() {
    let directory = tempfile::tempdir().unwrap();
    let binary = fake_stdio_binary(
        directory.path(),
        "0.130.0",
        Some(("chatgpt", "fixture@example.com")),
    );
    let by_email = stdio_adapter(
        directory.path(),
        binary.clone(),
        Some("fixture@example.com".into()),
        false,
    );
    assert!(attach_stdio(&by_email).await.is_ok());

    let by_kind = stdio_adapter(
        directory.path(),
        binary.clone(),
        Some("chatgpt".into()),
        false,
    );
    assert!(attach_stdio(&by_kind).await.is_ok());

    let mismatch = stdio_adapter(
        directory.path(),
        binary.clone(),
        Some("someone@else.invalid".into()),
        false,
    );
    let error = match attach_stdio(&mismatch).await {
        Ok(_) => panic!("mismatched account must be rejected"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("account does not match"),
        "{error}"
    );

    let no_account = fake_stdio_binary(directory.path(), "0.130.0", None);
    let pinned = stdio_adapter(
        directory.path(),
        no_account,
        Some("fixture@example.com".into()),
        false,
    );
    let error = match attach_stdio(&pinned).await {
        Ok(_) => panic!("missing account must be rejected"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("account does not match"),
        "{error}"
    );
}

#[tokio::test]
async fn external_stdio_version_gate_can_be_relaxed() {
    let directory = tempfile::tempdir().unwrap();
    let binary = fake_stdio_binary(
        directory.path(),
        "0.129.0",
        Some(("chatgpt", "fixture@example.com")),
    );
    let strict = stdio_adapter(directory.path(), binary.clone(), None, false);
    let error = match attach_stdio(&strict).await {
        Ok(_) => panic!("old release must be rejected"),
        Err(error) => error,
    };
    assert!(
        format!("{error}").contains("older than the minimum supported"),
        "{error}"
    );

    let relaxed = stdio_adapter(directory.path(), binary, None, true);
    assert!(attach_stdio(&relaxed).await.is_ok());
}

#[tokio::test]
async fn initialize_and_account_failures_are_protocol_errors() {
    let directory = tempfile::tempdir().unwrap();
    let binary = fake_binary(directory.path());

    let initialize_error = async {
        let store = FakeStore::new(directory.path().join("initialize-error"));
        let server = FakeServer::start(Arc::clone(&store)).await;
        store
            .override_method("initialize", Override::Error(-32600, "denied".into()))
            .await;
        let adapter = external_adapter(&store, &server.socket, &binary);
        let candidate = adapter
            .discover()
            .await
            .unwrap()
            .into_iter()
            .find(|candidate| {
                candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
            })
            .unwrap();
        attach_error(&adapter, &candidate).await
    }
    .await;
    assert!(format!("{initialize_error}").contains("denied"));

    let malformed_initialize = async {
        let store = FakeStore::new(directory.path().join("initialize-malformed"));
        let server = FakeServer::start(Arc::clone(&store)).await;
        store
            .override_method(
                "initialize",
                Override::Result(serde_json::json!({"codexHome": 5})),
            )
            .await;
        let adapter = external_adapter(&store, &server.socket, &binary);
        let candidate = adapter
            .discover()
            .await
            .unwrap()
            .into_iter()
            .find(|candidate| {
                candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
            })
            .unwrap();
        attach_error(&adapter, &candidate).await
    }
    .await;
    assert!(matches!(
        malformed_initialize,
        whalerein_hub_codex::AdapterError::Protocol(_)
    ));

    let account_error = async {
        let store = FakeStore::new(directory.path().join("account-error"));
        let server = FakeServer::start(Arc::clone(&store)).await;
        store
            .override_method("account/read", Override::Error(-32600, "denied".into()))
            .await;
        let adapter = external_adapter(&store, &server.socket, &binary);
        let candidate = adapter
            .discover()
            .await
            .unwrap()
            .into_iter()
            .find(|candidate| {
                candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
            })
            .unwrap();
        attach_error(&adapter, &candidate).await
    }
    .await;
    assert!(format!("{account_error}").contains("denied"));

    let malformed_account = async {
        let store = FakeStore::new(directory.path().join("account-malformed"));
        let server = FakeServer::start(Arc::clone(&store)).await;
        store
            .override_method(
                "account/read",
                Override::Result(serde_json::json!({"account": 5})),
            )
            .await;
        let adapter = external_adapter(&store, &server.socket, &binary);
        let candidate = adapter
            .discover()
            .await
            .unwrap()
            .into_iter()
            .find(|candidate| {
                candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
            })
            .unwrap();
        attach_error(&adapter, &candidate).await
    }
    .await;
    assert!(matches!(
        malformed_account,
        whalerein_hub_codex::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn external_version_mismatch_is_rejected_unless_relaxed() {
    let directory = tempfile::tempdir().unwrap();
    let mut store = FakeStore::new(directory.path().join("codex-home"));
    Arc::get_mut(&mut store).unwrap().server_version = "0.129.0".into();
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    let strict = external_adapter(&store, &server.socket, &binary);
    let candidate = strict
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| {
            candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
        })
        .unwrap();
    let error = attach_error(&strict, &candidate).await;
    assert!(
        format!("{error}").contains("older than the minimum supported"),
        "{error}"
    );

    let relaxed = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(binary),
        codex_home: Some(directory.path().join("local")),
        label: "Fake Codex".into(),
        externals: vec![ExternalEndpoint {
            label: "Fake Codex".into(),
            descriptor: format!("unix:{}", server.socket.display()),
            data_root: store.home.clone(),
            store_id: None,
            opt_in: false,
            expected_account: None,
        }],
        allow_unverified_version: true,
        request_timeout: Duration::from_secs(3),
        approval_ttl: Duration::from_secs(60),
        launch_timeout: Duration::from_secs(3),
    });
    let candidate = relaxed
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| {
            candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
        })
        .unwrap();
    assert!(relaxed.attach(&candidate).await.is_ok());
}

#[tokio::test]
async fn external_unverifiable_release_is_rejected_without_an_opt_in() {
    let directory = tempfile::tempdir().unwrap();
    let store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&store)).await;
    let binary = fake_binary(directory.path());
    store
        .override_method(
            "initialize",
            Override::Result(serde_json::json!({
                "userAgent": "garbage",
                "codexHome": store.home.to_string_lossy(),
                "platformFamily": "unix",
                "platformOs": "macos",
            })),
        )
        .await;
    let adapter = external_adapter(&store, &server.socket, &binary);
    let candidate = adapter
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|candidate| {
            candidate.endpoint.descriptor == format!("unix:{}", server.socket.display())
        })
        .unwrap();
    let error = attach_error(&adapter, &candidate).await;
    assert!(
        format!("{error}").contains("minimum"),
        "an unverifiable external release must not attach without an opt-in: {error}"
    );
}

#[tokio::test]
async fn warning_notifications_become_display_safe_notices() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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
        .notify(serde_json::json!({
            "method": "warning",
            "params": {"threadId": thread, "message": "careful"},
        }))
        .await;
    match next_event(&mut watch).await {
        SourceEvent::HistoryBatch { messages, .. } => {
            assert_eq!(messages[0].role, "notice");
            assert!(matches!(
                &messages[0].blocks[0],
                whalerein_hub::HistoryBlock::Notice(notice)
                    if notice.category == whalerein_hub::NoticeCategory::Context
                        && notice.state == whalerein_hub::NoticeState::Completed
            ));
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn item_started_publishes_tool_preparation() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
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
        .notify(serde_json::json!({
            "method": "item/started",
            "params": {
                "threadId": thread,
                "turnId": "turn-1",
                "item": {"type": "commandExecution", "id": "call-1", "command": "ls"}
            },
        }))
        .await;
    match next_event(&mut watch).await {
        SourceEvent::HistoryBatch { messages, .. } => {
            assert_eq!(messages[0].role, "tool");
            assert!(matches!(
                &messages[0].blocks[0],
                whalerein_hub::HistoryBlock::ToolActivity(activity)
                    if activity.call_id == "call-1"
                        && activity.stages == vec![whalerein_hub::ToolStage::Preparation]
            ));
        }
        other => panic!("unexpected {other:?}"),
    }
}

/// The pinned `commandExecution` item carries the authoritative terminal
/// `status` (`completed`, `failed`, `declined`, `inProgress`). Dropping it made
/// every completed command report `ToolOutcome::Unknown`, so a failed command
/// was indistinguishable from an unsettled one.
#[tokio::test]
async fn command_execution_status_maps_to_the_tool_outcome() {
    use whalerein_hub::types::{HistoryBlock, ToolOutcome};

    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let turn_id = store.thread(&thread).await.unwrap().turns[0].id.clone();
    let mut watch = connection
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

    // Live path: `item/completed` is the authoritative result state.
    let failed = serde_json::json!({
        "type": "commandExecution",
        "id": "call-failed",
        "command": "false",
        "commandActions": [],
        "cwd": "/tmp/project",
        "status": "failed",
        "aggregatedOutput": "boom",
    });
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": turn_id, "item": failed, "completedAtMs": 2_000},
        }))
        .await;
    let outcome = loop {
        match next_event(&mut watch).await {
            SourceEvent::HistoryBatch { messages, .. } => {
                if let Some(message) = messages
                    .iter()
                    .find(|message| message.message_id == "call-failed")
                {
                    let HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
                        panic!("expected tool activity for a command item");
                    };
                    break activity.outcome;
                }
            }
            _ => continue,
        }
    };
    assert_eq!(
        outcome,
        ToolOutcome::Failed,
        "a native failed command must be reported as a failed tool activity"
    );

    // History path: a committed completed command must not stay unsettled.
    let completed = serde_json::json!({
        "type": "commandExecution",
        "id": "call-completed",
        "command": "true",
        "commandActions": [],
        "cwd": "/tmp/project",
        "status": "completed",
        "aggregatedOutput": "ok",
    });
    {
        let mut threads = store.threads.lock().await;
        let turn = threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .and_then(|entry| entry.turns.iter_mut().find(|turn| turn.id == turn_id))
            .expect("seed turn");
        turn.items.push(completed);
    }
    let history = connection
        .read_history(&session(&thread), None, 50)
        .await
        .unwrap();
    let message = history
        .messages
        .iter()
        .find(|message| message.message_id == "call-completed")
        .expect("completed command in committed history");
    let HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
        panic!("expected tool activity for a committed command item");
    };
    assert_eq!(
        activity.outcome,
        ToolOutcome::Succeeded,
        "a native completed command must be reported as a succeeded tool activity"
    );
}

/// A routine command can print megabytes of stdout/stderr. `aggregatedOutput`
/// is projected as both the row fallback and the tool result, so it must use
/// the same bounded projection as every other tool item: one HistoryBatch is
/// sealed as a single watch event and a >1 MiB event cannot be encoded as a
/// relay frame, which would recycle the whole relay connection.
#[tokio::test]
async fn oversized_command_output_stays_bounded_in_live_history() {
    use whalerein_hub::types::{HistoryBlock, ToolResultPart};

    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let turn_id = store.thread(&thread).await.unwrap().turns[0].id.clone();
    let mut watch = connection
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

    // 8 KiB tool payload plus the one-character truncation marker.
    let bound = 8 * 1024 + '…'.len_utf8();
    let huge_output = format!("START-MARKER{}TAIL-MARKER", "x".repeat(1_200_000));
    let item = serde_json::json!({
        "type": "commandExecution",
        "id": "call-huge-output",
        "command": "cat build.log",
        "commandActions": [],
        "cwd": "/tmp/project",
        "status": "completed",
        "aggregatedOutput": huge_output,
    });
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": turn_id, "item": item, "completedAtMs": 2_000},
        }))
        .await;
    let message = loop {
        match next_event(&mut watch).await {
            SourceEvent::HistoryBatch { messages, .. } => {
                if let Some(message) = messages
                    .into_iter()
                    .find(|message| message.message_id == "call-huge-output")
                {
                    break message;
                }
            }
            other => panic!("unexpected event while waiting for the command row: {other:?}"),
        }
    };
    assert!(
        message.text.len() <= bound,
        "aggregatedOutput must be bounded to the tool payload budget, got {} bytes",
        message.text.len()
    );
    assert!(message.text.starts_with("START-MARKER"));
    assert!(
        message.text.ends_with('…'),
        "truncated command output must be marked: {:?}",
        &message.text[message.text.len().saturating_sub(32)..]
    );
    assert!(!message.text.contains("TAIL-MARKER"));
    let HistoryBlock::ToolActivity(activity) = &message.blocks[0] else {
        panic!("expected ToolActivity for a command item");
    };
    let ToolResultPart::Text { text } = &activity.result[0] else {
        panic!("expected the command result text");
    };
    assert!(
        text.len() <= bound,
        "the tool result copy must be bounded too, got {} bytes",
        text.len()
    );
    assert_eq!(text, &message.text);
    let serialized = serde_json::to_vec(&message).expect("bounded row serializes");
    assert!(
        serialized.len() < 64 * 1024,
        "a bounded tool row must stay far below the 1 MiB relay frame bound, got {} bytes",
        serialized.len()
    );

    // With no captured output the row falls back to the command itself; a
    // large inline command/script must not bypass the same bound.
    let huge_command = format!("bash -c '{}'", "y".repeat(1_200_000));
    let item = serde_json::json!({
        "type": "commandExecution",
        "id": "call-huge-command",
        "command": huge_command,
        "commandActions": [],
        "cwd": "/tmp/project",
        "status": "completed",
        "aggregatedOutput": null,
    });
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {"threadId": thread, "turnId": turn_id, "item": item, "completedAtMs": 2_100},
        }))
        .await;
    let fallback = loop {
        match next_event(&mut watch).await {
            SourceEvent::HistoryBatch { messages, .. } => {
                if let Some(message) = messages
                    .into_iter()
                    .find(|message| message.message_id == "call-huge-command")
                {
                    break message;
                }
            }
            other => panic!("unexpected event while waiting for the command row: {other:?}"),
        }
    };
    assert!(
        fallback.text.len() <= bound,
        "the command fallback must be bounded too, got {} bytes",
        fallback.text.len()
    );
    assert!(fallback.text.starts_with("bash -c '"));
    assert!(fallback.text.ends_with('…'));
}

/// The history byte budget belongs to the adapter that owns the pagination
/// cursors: a page must keep its newest rows within the caller's budget and
/// return a continuation for the trimmed older rows instead of handing the
/// Hub an over-budget page to repair.
#[tokio::test]
async fn budgeted_history_page_keeps_newest_rows_and_pages_older_ones() {
    let directory = tempfile::tempdir().unwrap();
    let (store, _server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    {
        let mut threads = store.threads.lock().await;
        let entry = threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .expect("seed thread");
        let turn = &mut entry.turns[0];
        let commands: Vec<serde_json::Value> = (0..60)
            .map(|index| {
                serde_json::json!({
                    "type": "commandExecution",
                    "id": format!("call-{index:03}"),
                    "command": format!("build step {index}"),
                    "commandActions": [],
                    "cwd": "/tmp/project",
                    "status": "completed",
                    "aggregatedOutput": format!("step-{index:03} {}", "o".repeat(10 * 1024)),
                })
            })
            .collect();
        // Keep the seeded user prompt first and the seeded assistant answer last.
        turn.items.splice(1..1, commands);
    }
    let limit = 100;
    let max_bytes = 384 * 1024;
    let page_budget = max_bytes * 4 / 5;

    let full = connection
        .read_history(&session(&thread), None, limit)
        .await
        .unwrap();
    assert_eq!(
        full.messages.len(),
        62,
        "an unbudgeted history read still returns every committed row"
    );
    assert!(full.complete);
    let newest = full.messages.last().unwrap();
    assert_eq!(newest.role, "assistant");
    assert_eq!(newest.text, "answer to seed");

    let mut seen: Vec<String> = Vec::new();
    let mut cursor: Option<HistoryCursor> = None;
    let mut pages = 0;
    loop {
        let page = connection
            .read_history_budgeted(&session(&thread), cursor.clone(), None, limit, max_bytes)
            .await
            .unwrap();
        pages += 1;
        assert!(pages <= 8, "budgeted paging must terminate");
        assert!(
            !page.messages.is_empty(),
            "a budgeted page keeps at least its newest row"
        );
        let bytes: usize = page
            .messages
            .iter()
            .map(|message| serde_json::to_vec(message).unwrap().len())
            .sum();
        assert!(
            bytes <= page_budget,
            "page {pages} exceeds the documented 4/5 budget: {bytes} > {page_budget}"
        );
        for message in &page.messages {
            assert!(
                !seen.contains(&message.message_id),
                "row {} appeared on two pages",
                message.message_id
            );
            seen.push(message.message_id.clone());
        }
        if pages == 1 {
            assert_eq!(
                page.messages.last().unwrap().text,
                "answer to seed",
                "the newest answer must survive on the first page"
            );
            assert!(
                !page.complete,
                "older rows were trimmed by the budget, so the page must continue"
            );
            assert!(page.next_cursor.is_some());
        }
        assert_eq!(
            page.complete,
            page.next_cursor.is_none(),
            "a complete page carries no continuation and an incomplete one must"
        );
        match page.next_cursor {
            Some(next) => cursor = Some(next),
            None => break,
        }
    }
    assert_eq!(
        seen.len(),
        62,
        "every committed row must stay reachable through the continuation: got {} rows over {pages} pages",
        seen.len()
    );
    for index in 0..60 {
        assert!(
            seen.contains(&format!("call-{index:03}")),
            "trimmed row call-{index:03} was not reachable through the continuation"
        );
    }
    assert!(seen.contains(&full.messages[0].message_id));
}

#[tokio::test]
async fn read_write_watch_establishes_attested_cut_and_chains_live_batches() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_turns("/tmp/project", 3).await;

    let mut watch = connection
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
    let baseline = watch
        .baseline
        .clone()
        .expect("read-write watch must establish a baseline cut");
    assert!(baseline.0.starts_with("codex-item:"));

    // First page attests the exact watch cut.
    let first = connection
        .read_history_at(&session(&thread), None, Some(baseline.clone()), 2)
        .await
        .unwrap();
    assert_eq!(first.head_cursor.as_ref(), Some(&baseline));
    assert_eq!(first.messages.len(), 2);
    assert!(!first.complete);
    let older_cursor = first.next_cursor.clone().expect("reverse cursor");
    assert!(older_cursor.0.starts_with("codex-before:"));

    // New committed turns chain from the watch baseline with codex-item cursors.
    let live_one = server.terminal_turn(&thread, "live follow-up 1").await;
    server
        .complete_turn(&thread, &live_one, "live answer 1")
        .await;
    let live_two = server.terminal_turn(&thread, "live follow-up 2").await;
    server
        .complete_turn(&thread, &live_two, "live answer 2")
        .await;
    let mut live_batches = Vec::new();
    for _ in 0..64 {
        match tokio::time::timeout(Duration::from_millis(500), watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                from,
                messages,
                cursor,
                ..
            })) => {
                live_batches.push((from, messages, cursor));
                if live_batches.len() == 4 {
                    break;
                }
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert_eq!(
        live_batches.len(),
        4,
        "expected user + assistant live batches for both turns"
    );
    assert_eq!(live_batches[0].0.as_ref(), Some(&baseline));
    for batch in &live_batches {
        assert!(batch.2 .0.starts_with("codex-item:"));
    }
    for pair in live_batches.windows(2) {
        assert_eq!(pair[1].0.as_ref(), Some(&pair[0].2));
    }

    // Paging older still attests the pinned watch cut despite newer live turns.
    let older = connection
        .read_history_at(
            &session(&thread),
            Some(older_cursor),
            Some(baseline.clone()),
            2,
        )
        .await
        .unwrap();
    assert_eq!(older.head_cursor.as_ref(), Some(&baseline));
    assert_eq!(older.messages.len(), 2);

    // Forward repair from the baseline returns only the new committed items.
    let repair = connection
        .read_history_at(&session(&thread), Some(baseline.clone()), None, 10)
        .await
        .unwrap();
    assert!(repair.complete);
    assert_eq!(repair.messages.len(), 4);
    assert_eq!(repair.head_cursor.as_ref(), Some(&live_batches[3].2));

    // Invalid cursors and nonexistent cuts fail closed instead of silently ignoring them.
    assert!(connection
        .read_history_at(
            &session(&thread),
            Some(HistoryCursor("history-start".into())),
            None,
            10,
        )
        .await
        .is_err());
    assert!(connection
        .read_history_at(
            &session(&thread),
            None,
            Some(HistoryCursor("codex-item:absent".into())),
            10,
        )
        .await
        .is_err());

    // An unmaterialized empty thread attests codex-empty.
    let empty_thread = store.seed_empty_thread("/tmp/project").await;
    let empty_watch = connection
        .watch(
            &session(&empty_thread),
            Interests {
                conversation: true,
                questions: false,
                approvals: false,
            },
        )
        .await
        .unwrap();
    let empty_cut = empty_watch.baseline.expect("empty thread baseline");
    assert_eq!(empty_cut, HistoryCursor("codex-empty".into()));
    let empty_page = connection
        .read_history_at(&session(&empty_thread), None, Some(empty_cut.clone()), 10)
        .await
        .unwrap();
    assert!(empty_page.complete);
    assert!(empty_page.messages.is_empty());
    assert_eq!(empty_page.head_cursor, Some(empty_cut));
}

#[tokio::test]
async fn watch_discards_buffered_batches_already_in_the_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    store
        .override_method("thread/resume", Override::Delay(Duration::from_millis(250)))
        .await;
    let pending = tokio::spawn({
        let connection = Arc::clone(&connection);
        let thread = thread.clone();
        async move {
            connection
                .watch(
                    &session(&thread),
                    Interests {
                        conversation: true,
                        questions: false,
                        approvals: false,
                    },
                )
                .await
                .unwrap()
        }
    });
    wait_for_log(&store, "thread/resume").await;
    // Commit two messages while the watch is still reading its baseline.
    let turn = server.terminal_turn(&thread, "buffered prompt").await;
    server
        .complete_turn(&thread, &turn, "buffered answer")
        .await;
    let mut watch = pending.await.unwrap();
    let baseline = watch.baseline.clone().expect("baseline cut");
    let snapshot = store.thread(&thread).await.expect("thread snapshot");
    let baseline_ids: Vec<String> = snapshot
        .turns
        .iter()
        .flat_map(|turn| turn.items.iter())
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .collect();
    assert!(baseline
        .0
        .strip_prefix("codex-item:")
        .is_some_and(|id| baseline_ids.iter().any(|known| known == id)));

    // Buffered history for items already in the snapshot must not be replayed.
    let mut replayed = Vec::new();
    let quiet = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
        match tokio::time::timeout_at(quiet, watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                cursor, messages, ..
            })) => replayed.push((
                cursor.0,
                messages
                    .into_iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
            )),
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        replayed.is_empty(),
        "history already in the baseline was replayed: {replayed:?}"
    );

    // New committed items still chain from the baseline in order.
    let next_turn = server.terminal_turn(&thread, "live prompt").await;
    server
        .complete_turn(&thread, &next_turn, "live answer")
        .await;
    let mut first_history = None;
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                from,
                messages,
                cursor,
                ..
            })) => {
                first_history = Some((from, messages, cursor));
                break;
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    let (from, messages, _) = first_history.expect("new live history");
    assert_eq!(from.as_ref(), Some(&baseline));
    assert!(messages
        .iter()
        .all(|message| !baseline_ids.contains(&message.message_id)));
    assert!(messages.iter().any(|message| message.text == "live prompt"));
}

#[tokio::test]
async fn watch_discards_buffered_tool_preparation_covered_by_the_baseline() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let turn_id = store.thread(&thread).await.unwrap().turns[0].id.clone();
    let command_id = "call-buffered";
    let item = serde_json::json!({
        "type": "commandExecution",
        "id": command_id,
        "command": "ls",
        "commandActions": [],
        "cwd": "/tmp/project",
        "status": "completed",
        "aggregatedOutput": "ok",
    });
    store
        .override_method("thread/resume", Override::Delay(Duration::from_millis(250)))
        .await;
    let pending = tokio::spawn({
        let connection = Arc::clone(&connection);
        let thread = thread.clone();
        async move {
            connection
                .watch(
                    &session(&thread),
                    Interests {
                        conversation: true,
                        questions: false,
                        approvals: false,
                    },
                )
                .await
                .unwrap()
        }
    });
    wait_for_log(&store, "thread/resume").await;
    // A command starts and settles while the watch is still reading its baseline.
    {
        let mut threads = store.threads.lock().await;
        let turn = threads
            .iter_mut()
            .find(|entry| entry.id == thread)
            .and_then(|entry| entry.turns.iter_mut().find(|turn| turn.id == turn_id))
            .expect("seed turn");
        turn.items.push(item.clone());
    }
    server
        .notify(serde_json::json!({
            "method": "item/started",
            "params": {"threadId": thread, "turnId": turn_id, "item": item},
        }))
        .await;
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": turn_id,
                "item": item,
                "completedAtMs": 1_000,
            },
        }))
        .await;
    let mut watch = pending.await.unwrap();
    let baseline = watch.baseline.clone().expect("baseline cut");
    assert_eq!(baseline.0, format!("codex-item:{command_id}"));

    let mut replayed = Vec::new();
    let quiet = tokio::time::Instant::now() + Duration::from_millis(200);
    loop {
        match tokio::time::timeout_at(quiet, watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                cursor, messages, ..
            })) => replayed.push((
                cursor.0,
                messages
                    .into_iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
            )),
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        replayed.is_empty(),
        "tool preparation or settled item already in the baseline was replayed: {replayed:?}"
    );
}

/// The replay guard covers a full history page, not a handful of events: with a
/// thread longer than one page and a buffered batch for every message of the
/// baseline snapshot, every replay is dropped.
///
/// The guard is an id-membership test because the pinned protocol has no
/// sequence or epoch (see `BASELINE_SNAPSHOT_MESSAGES`); this test pins that it
/// keeps covering the protocol's maximum history page.
#[tokio::test]
async fn watch_drops_buffered_replays_covering_a_full_history_page() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    // 60 completed turns = 120 committed messages, more than one history page.
    let thread = store.seed_turns("/tmp/project", 60).await;
    let snapshot = store.thread(&thread).await.expect("thread snapshot");
    let mut page: Vec<(String, serde_json::Value)> = snapshot
        .turns
        .iter()
        .flat_map(|turn| {
            turn.items
                .iter()
                .map(|item| (turn.id.clone(), item.clone()))
        })
        .collect();
    assert!(page.len() > 100);
    // Newest first, exactly the baseline snapshot page.
    page.reverse();
    page.truncate(100);

    store
        .override_method("thread/resume", Override::Delay(Duration::from_millis(400)))
        .await;
    let pending = tokio::spawn({
        let connection = Arc::clone(&connection);
        let thread = thread.clone();
        async move {
            connection
                .watch(
                    &session(&thread),
                    Interests {
                        conversation: true,
                        questions: false,
                        approvals: false,
                    },
                )
                .await
                .unwrap()
        }
    });
    wait_for_log(&store, "thread/resume").await;
    // Buffer one replay per message of the baseline snapshot while the watch is
    // still reading that snapshot.
    for (turn_id, item) in &page {
        server
            .notify(serde_json::json!({
                "method": "item/completed",
                "params": {
                    "threadId": thread,
                    "turnId": turn_id,
                    "item": item,
                    "completedAtMs": 1_000,
                },
            }))
            .await;
    }
    let mut watch = pending.await.unwrap();
    let baseline = watch.baseline.clone().expect("baseline cut");
    let mut replayed = Vec::new();
    let quiet = tokio::time::Instant::now() + Duration::from_millis(300);
    loop {
        match tokio::time::timeout_at(quiet, watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                cursor, messages, ..
            })) => replayed.push((
                cursor.0,
                messages
                    .into_iter()
                    .map(|message| message.message_id)
                    .collect::<Vec<_>>(),
            )),
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert!(
        replayed.is_empty(),
        "history inside the baseline snapshot page was replayed: {replayed:?}"
    );

    // The wider guard still lets new committed items chain forward in order.
    let turn = server.terminal_turn(&thread, "live prompt").await;
    server.complete_turn(&thread, &turn, "live answer").await;
    let mut live = Vec::new();
    for _ in 0..32 {
        match tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                from,
                messages,
                cursor,
                ..
            })) => {
                live.push((from, messages, cursor));
                if live.len() == 2 {
                    break;
                }
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert_eq!(
        live.len(),
        2,
        "expected the user and assistant live batches"
    );
    assert_eq!(live[0].0.as_ref(), Some(&baseline));
    assert!(live
        .windows(2)
        .all(|pair| pair[1].0.as_ref() == Some(&pair[0].2)));
}

/// The pinned protocol cannot order a batch against the baseline cursor: item
/// notifications and history cursors carry no sequence or epoch, so a batch
/// delayed past the baseline snapshot page cannot be proven to be a replay.
///
/// The adapter forwards it. Replaying an old message is the documented residual
/// (clients reconcile through the Hub history head); silently dropping a batch
/// that might be live would lose history, so this test pins the safe direction
/// and the edge of the provable window.
#[tokio::test]
async fn watch_forwards_unclassifiable_batches_beyond_the_baseline_page() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_turns("/tmp/project", 60).await;
    let snapshot = store.thread(&thread).await.expect("thread snapshot");
    let oldest_turn = snapshot.turns.first().expect("seed turn").clone();
    let oldest = oldest_turn.items.first().expect("seed item").clone();
    let oldest_id = oldest["id"].as_str().expect("item id").to_owned();
    let newest_ids: Vec<String> = snapshot
        .turns
        .iter()
        .flat_map(|turn| turn.items.iter())
        .filter_map(|item| item["id"].as_str().map(str::to_owned))
        .rev()
        .take(100)
        .collect();
    assert!(
        !newest_ids.contains(&oldest_id),
        "the delayed item must be outside the baseline snapshot page"
    );

    store
        .override_method("thread/resume", Override::Delay(Duration::from_millis(400)))
        .await;
    let pending = tokio::spawn({
        let connection = Arc::clone(&connection);
        let thread = thread.clone();
        async move {
            connection
                .watch(
                    &session(&thread),
                    Interests {
                        conversation: true,
                        questions: false,
                        approvals: false,
                    },
                )
                .await
                .unwrap()
        }
    });
    wait_for_log(&store, "thread/resume").await;
    server
        .notify(serde_json::json!({
            "method": "item/completed",
            "params": {
                "threadId": thread,
                "turnId": oldest_turn.id,
                "item": oldest,
                "completedAtMs": 1_000,
            },
        }))
        .await;
    let mut watch = pending.await.unwrap();
    let baseline = watch.baseline.clone().expect("baseline cut");
    let mut forwarded = None;
    for _ in 0..4 {
        match tokio::time::timeout(Duration::from_secs(2), watch.events.recv()).await {
            Ok(Some(SourceEvent::HistoryBatch {
                from,
                messages,
                cursor,
                ..
            })) => {
                forwarded = Some((from, messages, cursor));
                break;
            }
            Ok(Some(_)) => continue,
            Ok(None) => break,
            Err(_) => break,
        }
    }
    let (from, messages, cursor) =
        forwarded.expect("an unclassifiable batch must be forwarded rather than silently dropped");
    assert_eq!(messages[0].message_id, oldest_id);
    assert_eq!(
        from.as_ref(),
        Some(&baseline),
        "the forwarded batch still chains from the watch baseline"
    );
    assert_eq!(cursor.0, format!("codex-item:{oldest_id}"));
}

#[tokio::test]
async fn multi_question_request_writes_one_combined_native_response() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut call = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "threadId": thread,
                "turnId": "turn-multi",
                "itemId": "item-multi",
                "questions": [
                    {
                        "id": "env",
                        "header": "Target",
                        "question": "Which environment?",
                        "options": [
                            {"label": "staging", "description": "Staging"},
                            {"label": "prod", "description": "Production"}
                        ],
                        "isOther": false
                    },
                    {
                        "id": "confirm",
                        "header": "Confirm",
                        "question": "Proceed?",
                        "options": [
                            {"label": "yes", "description": "Continue"},
                            {"label": "no", "description": "Abort"}
                        ],
                        "isOther": true
                    }
                ]
            }),
        )
        .await;

    let questions = wait_for_questions(&connection, Some(&session(&thread)), 2).await;
    let env_q = questions
        .iter()
        .find(|q| q.native_id.ends_with(":env"))
        .unwrap()
        .clone();
    let confirm_q = questions
        .iter()
        .find(|q| q.native_id.ends_with(":confirm"))
        .unwrap()
        .clone();

    // Answering the first question must NOT write a partial JSON-RPC response.
    let first = connection
        .answer_question(
            &env_q,
            QuestionAnswer {
                selected: vec!["staging".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(first, ExecutionOutcome::Confirmed(_)));
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(
        call.try_response().is_none(),
        "partial multi-question answer must not write a premature JSON-RPC response"
    );

    // Answering the final question writes one combined response with both keys.
    let second = connection
        .answer_question(
            &confirm_q,
            QuestionAnswer {
                selected: vec!["yes".into()],
                free_text: Some("ship it".into()),
            },
        )
        .await
        .unwrap();
    assert!(matches!(second, ExecutionOutcome::Confirmed(_)));
    let response = call.response().await;
    assert_eq!(
        response["answers"]["env"]["answers"],
        serde_json::json!(["staging"])
    );
    assert_eq!(
        response["answers"]["confirm"]["answers"],
        serde_json::json!(["yes", "ship it"])
    );
    assert!(connection
        .questions(Some(&session(&thread)))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn multi_question_batch_api_answers_and_cancels_cleanly() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    assert!(connection.supports_question_batches());

    let call = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "threadId": thread,
                "turnId": "turn-batch",
                "itemId": "item-batch",
                "questions": [
                    {
                        "id": "q1",
                        "header": "First",
                        "question": "One?",
                        "options": [{"label": "a", "description": "Option A"}],
                        "isOther": false
                    },
                    {
                        "id": "q2",
                        "header": "Second",
                        "question": "Two?",
                        "options": [{"label": "b", "description": "Option B"}],
                        "isOther": true
                    }
                ]
            }),
        )
        .await;
    wait_for_questions(&connection, Some(&session(&thread)), 2).await;

    let inventory = connection
        .question_batches(&session(&thread))
        .await
        .unwrap();
    assert_eq!(inventory.batches.len(), 1);
    let batch = inventory.batches[0].clone();
    assert_eq!(batch.questions.len(), 2);

    let outcome = connection
        .answer_question_batch(
            &batch,
            &[
                whalerein_hub::question::BatchAnswerItem {
                    id: "q1".into(),
                    selected: vec!["a".into()],
                    custom: None,
                },
                whalerein_hub::question::BatchAnswerItem {
                    id: "q2".into(),
                    selected: vec!["b".into()],
                    custom: Some("note".into()),
                },
            ],
            None,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    let response = call.response().await;
    assert_eq!(
        response["answers"]["q1"]["answers"],
        serde_json::json!(["a"])
    );
    assert_eq!(
        response["answers"]["q2"]["answers"],
        serde_json::json!(["b", "note"])
    );

    // Cancellation writes a JSON-RPC error response and resolves all questions in the batch.
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: true,
                approvals: false,
            },
        )
        .await
        .unwrap();
    let cancel_call = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "threadId": thread,
                "turnId": "turn-cancel",
                "itemId": "item-cancel",
                "questions": [
                    {"id": "c1", "header": "", "question": "Cancel 1?", "options": [{"label": "ok", "description": ""}], "isOther": false},
                    {"id": "c2", "header": "", "question": "Cancel 2?", "options": [{"label": "ok", "description": ""}], "isOther": false}
                ]
            }),
        )
        .await;
    wait_for_questions(&connection, Some(&session(&thread)), 2).await;
    let cancel_batch = connection
        .question_batches(&session(&thread))
        .await
        .unwrap()
        .batches
        .pop()
        .unwrap();
    let cancel_outcome = connection
        .cancel_question_batch(&cancel_batch)
        .await
        .unwrap();
    assert!(matches!(cancel_outcome, ExecutionOutcome::Confirmed(_)));
    let cancel_reply = cancel_call.response().await;
    assert!(cancel_reply.get("error").is_some());
    assert!(connection
        .questions(Some(&session(&thread)))
        .await
        .unwrap()
        .is_empty());

    let mut resolved = Vec::new();
    for _ in 0..8 {
        match tokio::time::timeout(Duration::from_millis(500), watch.events.recv()).await {
            Ok(Some(SourceEvent::QuestionResolved { native_id })) => {
                resolved.push(native_id);
                if resolved.len() == 2 {
                    break;
                }
            }
            Ok(Some(_)) => continue,
            _ => break,
        }
    }
    assert_eq!(resolved.len(), 2);
}

/// Every member of a multi-question `answer_question_batch` must be announced
/// as `QuestionResolved` to open watchers once the native response is written.
/// The native `serverRequest/resolved` notification arrives only after the
/// batch has left the Hub registry's pending set, so the adapter is the owning
/// boundary that must publish resolution itself (mirroring the cancel path).
#[tokio::test]
async fn answered_question_batch_publishes_question_resolved_for_every_member() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: true,
                approvals: false,
            },
        )
        .await
        .unwrap();

    let call = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "threadId": thread,
                "turnId": "turn-answered-batch",
                "itemId": "item-answered-batch",
                "questions": [
                    {
                        "id": "q1",
                        "header": "First",
                        "question": "One?",
                        "options": [{"label": "a", "description": "Option A"}],
                        "isOther": false
                    },
                    {
                        "id": "q2",
                        "header": "Second",
                        "question": "Two?",
                        "options": [{"label": "b", "description": "Option B"}],
                        "isOther": true
                    }
                ]
            }),
        )
        .await;

    let mut requested = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while requested.len() < 2 {
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Some(SourceEvent::QuestionRequested(request))) => {
                requested.push(request.native_id);
            }
            Ok(Some(_)) => continue,
            Ok(None) => panic!("watch stream closed before both questions were requested"),
            Err(_) => panic!("timed out waiting for both QuestionRequested events"),
        }
    }
    requested.sort();
    requested.dedup();
    assert_eq!(requested.len(), 2, "two distinct sub-questions requested");

    let inventory = connection
        .question_batches(&session(&thread))
        .await
        .unwrap();
    assert_eq!(inventory.batches.len(), 1);
    let batch = inventory.batches[0].clone();
    assert_eq!(batch.questions.len(), 2);

    let outcome = connection
        .answer_question_batch(
            &batch,
            &[
                whalerein_hub::question::BatchAnswerItem {
                    id: "q1".into(),
                    selected: vec!["a".into()],
                    custom: None,
                },
                whalerein_hub::question::BatchAnswerItem {
                    id: "q2".into(),
                    selected: vec!["b".into()],
                    custom: Some("note".into()),
                },
            ],
            None,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    let response = call.response().await;
    assert_eq!(
        response["answers"]["q1"]["answers"],
        serde_json::json!(["a"])
    );
    assert_eq!(
        response["answers"]["q2"]["answers"],
        serde_json::json!(["b", "note"])
    );

    // The answer is confirmed, but the native `serverRequest/resolved`
    // notification races `finish_batch` and cannot be the only resolution
    // signal: watchers must observe both aliases resolving from the adapter.
    let mut resolved = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(300);
    while resolved.len() < 2 {
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Some(SourceEvent::QuestionResolved { native_id })) => resolved.push(native_id),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("watch stream closed before both resolutions were published"),
            Err(_) => break,
        }
    }
    resolved.sort();
    resolved.dedup();
    assert_eq!(
        resolved, requested,
        "answering a two-question batch must publish QuestionResolved for both members within the watch window"
    );

    // The later native resolution notification must not publish a second copy.
    let mut duplicates = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Some(SourceEvent::QuestionResolved { native_id })) => duplicates.push(native_id),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("watch stream closed while checking for duplicate resolutions"),
            Err(_) => break,
        }
    }
    assert!(
        duplicates.is_empty(),
        "native resolution and adapter publication must not both emit QuestionResolved: {duplicates:?}"
    );
}

/// Legacy single-question `answer_question` follows the same settlement and
/// must publish `QuestionResolved` for its member once the native reply is
/// confirmed.
#[tokio::test]
async fn answered_legacy_question_publishes_question_resolved() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: true,
                approvals: false,
            },
        )
        .await
        .unwrap();

    let call = server
        .request_user_input(
            &thread,
            "turn-legacy-answer",
            "item-legacy-answer",
            "q1",
            false,
        )
        .await;
    let request = match next_event(&mut watch).await {
        SourceEvent::QuestionRequested(request) => request,
        other => panic!("expected QuestionRequested, got {other:?}"),
    };

    let outcome = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["Yes".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    let response = call.response().await;
    assert_eq!(
        response["answers"]["q1"]["answers"],
        serde_json::json!(["Yes"])
    );

    let resolved = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match watch.events.recv().await {
                Some(SourceEvent::QuestionResolved { native_id }) => return native_id,
                Some(_) => continue,
                None => panic!("watch stream closed before the resolution was published"),
            }
        }
    })
    .await
    .expect("answered legacy question must publish QuestionResolved");
    assert_eq!(resolved, request.native_id);

    let mut duplicates = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Some(SourceEvent::QuestionResolved { native_id })) => duplicates.push(native_id),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("watch stream closed while checking for duplicate resolutions"),
            Err(_) => break,
        }
    }
    assert!(
        duplicates.is_empty(),
        "legacy answer must publish exactly one QuestionResolved: {duplicates:?}"
    );
}

/// `resolve_approval` shares the same settlement race as question answers: the
/// native `serverRequest/resolved` arrives after the approval left the pending
/// set, so a confirmed decision must publish `ApprovalResolved` itself for
/// watchers (and for the Hub's State revision refresh).
#[tokio::test]
async fn confirmed_approval_resolution_publishes_approval_resolved() {
    let directory = tempfile::tempdir().unwrap();
    let (store, server, _adapter, connection) = external_harness(directory.path()).await;
    let thread = store.seed_thread("/tmp/project", "seed").await;
    let mut watch = connection
        .watch(
            &session(&thread),
            Interests {
                conversation: false,
                questions: false,
                approvals: true,
            },
        )
        .await
        .unwrap();

    let call = server
        .request_approval(
            &thread,
            "turn-approval-resolved",
            "item-approval-resolved",
            None,
        )
        .await;
    let request = match next_event(&mut watch).await {
        SourceEvent::ApprovalRequested(request) => request,
        other => panic!("expected ApprovalRequested, got {other:?}"),
    };

    let outcome = connection
        .resolve_approval(&request, Decision::Approve)
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    assert_eq!(call.response().await["decision"], "accept");

    let resolved = tokio::time::timeout(Duration::from_millis(300), async {
        loop {
            match watch.events.recv().await {
                Some(SourceEvent::ApprovalResolved { native_id }) => return native_id,
                Some(_) => continue,
                None => panic!("watch stream closed before the resolution was published"),
            }
        }
    })
    .await
    .expect("confirmed approval resolution must publish ApprovalResolved");
    assert_eq!(resolved, request.native_id);

    let mut duplicates = Vec::new();
    let deadline = tokio::time::Instant::now() + Duration::from_millis(250);
    loop {
        match tokio::time::timeout_at(deadline, watch.events.recv()).await {
            Ok(Some(SourceEvent::ApprovalResolved { native_id })) => duplicates.push(native_id),
            Ok(Some(_)) => continue,
            Ok(None) => panic!("watch stream closed while checking for duplicate resolutions"),
            Err(_) => break,
        }
    }
    assert!(
        duplicates.is_empty(),
        "confirmed resolution must publish exactly one ApprovalResolved: {duplicates:?}"
    );
}

/// Minimal delegating adapter used to observe the exact connection the Hub
/// attaches to the real Codex adapter without a transport router.
struct CapturingCodexAdapter {
    inner: CodexAdapter,
    attached: Arc<std::sync::Mutex<Option<Arc<dyn AgentConnection>>>>,
}

#[async_trait::async_trait]
impl AgentAdapter for CapturingCodexAdapter {
    fn product_key(&self) -> &'static str {
        self.inner.product_key()
    }

    async fn discover(
        &self,
    ) -> Result<Vec<whalerein_hub::AgentCandidate>, whalerein_hub::AdapterError> {
        self.inner.discover().await
    }

    async fn attach(
        &self,
        candidate: &whalerein_hub::AgentCandidate,
    ) -> Result<whalerein_hub::AttachedInstance, whalerein_hub::AdapterError> {
        let instance = self.inner.attach(candidate).await?;
        *self.attached.lock().expect("capture lock") = Some(Arc::clone(&instance.connection));
        Ok(instance)
    }
}

/// Cross-layer proof for the answered-batch lifecycle: with a real Hub watch
/// open on a real Codex adapter, pending questions create Hub aliases that pin
/// `needs_confirmation` in `ListSessions`; confirming the answer must route one
/// `QuestionResolved` per member through the Hub watch (the signal the
/// transport uses to refresh the Questions descriptor) and clear the session's
/// `needs_confirmation` flag instead of leaving the aliases active for the
/// five-minute approval TTL.
#[tokio::test]
async fn answered_question_batch_clears_hub_alias_and_notifies_watchers() {
    let directory = tempfile::tempdir().unwrap();
    let codex_store = FakeStore::new(directory.path().join("codex-home"));
    let server = FakeServer::start(Arc::clone(&codex_store)).await;
    let binary = fake_binary(directory.path());
    let inner = external_adapter(&codex_store, &server.socket, &binary);
    let attached_connection: Arc<std::sync::Mutex<Option<Arc<dyn AgentConnection>>>> =
        Arc::new(std::sync::Mutex::new(None));
    let adapter = Arc::new(CapturingCodexAdapter {
        inner,
        attached: Arc::clone(&attached_connection),
    });
    let thread = codex_store.seed_thread("/tmp/project", "seed").await;

    let hub = whalerein_hub::Hub::open_with_limits(
        whalerein_hub::HubConfig::new(directory.path().join("hub")),
        whalerein_hub::IsolationConfig::default(),
    )
    .unwrap();
    hub.set_authority(
        whalerein_hub::AuthorityId::cloud("acct", "ws").unwrap(),
        whalerein_hub::ServiceMode::Cloud,
    )
    .unwrap();
    let device = whalerein_hub::DeviceId::parse("phone-hub-alias").unwrap();
    hub.admit_cloud_device(
        &device,
        whalerein_hub::PublicKeyRef::from_public_key(b"pk-hub-alias"),
        whalerein_hub::Rights::FULL,
    )
    .unwrap();
    hub.register_adapter(adapter).unwrap();
    let source = hub
        .discover()
        .await
        .unwrap()
        .into_iter()
        .next()
        .expect("discovered Codex source");
    if let whalerein_hub::StoreKind::Shared { store_id, .. } = &source.candidate.store {
        hub.set_store_consent(store_id, true).unwrap();
    }
    let attached = hub.attach(&source).await.unwrap();
    hub.set_checked(&attached.public_id, true).unwrap();
    hub.refresh_inventory(&attached.public_id).await.unwrap();
    let connection = attached_connection
        .lock()
        .unwrap()
        .clone()
        .expect("the Hub attached the Codex connection");
    let sessions = hub.sessions(&device, &attached.public_id).unwrap();
    assert_eq!(sessions.sessions.len(), 1, "one listed Codex session");
    let public_session = sessions.sessions[0].session_id.clone();
    let mut watch = hub.watch(&device, &public_session).await.unwrap();

    let call = server
        .request_raw(
            "item/tool/requestUserInput",
            serde_json::json!({
                "threadId": thread,
                "turnId": "turn-hub-alias",
                "itemId": "item-hub-alias",
                "questions": [
                    {
                        "id": "q1",
                        "header": "First",
                        "question": "One?",
                        "options": [{"label": "a", "description": "Option A"}],
                        "isOther": false
                    },
                    {
                        "id": "q2",
                        "header": "Second",
                        "question": "Two?",
                        "options": [{"label": "b", "description": "Option B"}],
                        "isOther": false
                    }
                ]
            }),
        )
        .await;

    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    let mut requested = 0usize;
    let mut alias_confirmation;
    loop {
        while let Ok(event) = watch.events.try_recv() {
            if matches!(event, whalerein_hub::RoutedEvent::QuestionRequested { .. }) {
                requested += 1;
            }
        }
        let list = hub.sessions(&device, &attached.public_id).unwrap();
        alias_confirmation = list
            .sessions
            .iter()
            .find(|session| session.session_id == public_session)
            .is_some_and(|session| session.needs_confirmation);
        if requested >= 2 && alias_confirmation {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        requested, 2,
        "the Hub watch must route both requested sub-questions as aliases"
    );
    assert!(
        alias_confirmation,
        "pending Codex question aliases must pin ListSessions.needs_confirmation"
    );

    let inventory = connection
        .question_batches(&session(&thread))
        .await
        .unwrap();
    assert_eq!(inventory.batches.len(), 1);
    let batch = inventory.batches[0].clone();
    let outcome = connection
        .answer_question_batch(
            &batch,
            &[
                whalerein_hub::question::BatchAnswerItem {
                    id: "q1".into(),
                    selected: vec!["a".into()],
                    custom: None,
                },
                whalerein_hub::question::BatchAnswerItem {
                    id: "q2".into(),
                    selected: vec!["b".into()],
                    custom: None,
                },
            ],
            None,
        )
        .await
        .unwrap();
    assert!(matches!(outcome, ExecutionOutcome::Confirmed(_)));
    let response = call.response().await;
    assert_eq!(
        response["answers"]["q1"]["answers"],
        serde_json::json!(["a"])
    );
    assert_eq!(
        response["answers"]["q2"]["answers"],
        serde_json::json!(["b"])
    );

    let deadline = tokio::time::Instant::now() + Duration::from_millis(600);
    let mut resolved = 0usize;
    let mut cleared;
    loop {
        while let Ok(event) = watch.events.try_recv() {
            if matches!(event, whalerein_hub::RoutedEvent::QuestionResolved { .. }) {
                resolved += 1;
            }
        }
        let list = hub.sessions(&device, &attached.public_id).unwrap();
        cleared = list
            .sessions
            .iter()
            .find(|session| session.session_id == public_session)
            .is_some_and(|session| !session.needs_confirmation);
        if resolved >= 2 && cleared {
            break;
        }
        if tokio::time::Instant::now() >= deadline {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        resolved, 2,
        "confirmed batch answers must route one QuestionResolved per member to watchers"
    );
    assert!(
        cleared,
        "answered Codex aliases must stop pinning needs_confirmation in Hub ListSessions"
    );

    // The native resolution notification arriving after the response write must
    // not produce extra Hub resolutions or flap the catalog flag again.
    tokio::time::sleep(Duration::from_millis(150)).await;
    while let Ok(event) = watch.events.try_recv() {
        if matches!(event, whalerein_hub::RoutedEvent::QuestionResolved { .. }) {
            resolved += 1;
        }
    }
    assert_eq!(
        resolved, 2,
        "Hub watchers must see each answered alias resolve exactly once"
    );
    let list = hub.sessions(&device, &attached.public_id).unwrap();
    assert!(
        list.sessions
            .iter()
            .find(|session| session.session_id == public_session)
            .is_some_and(|session| !session.needs_confirmation),
        "needs_confirmation must stay clear after the native resolution race"
    );
}
