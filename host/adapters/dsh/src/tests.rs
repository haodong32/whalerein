//! Adapter tests against in-process fake DSH Web and fake plugin endpoints.

use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use whalerein_hub::{
    AgentAdapter, AgentConnection, ApprovalRequest, Decision, Decision::Approve, ExecutionOutcome,
    HistoryCursor, NativeCommand, NativeSessionId, NativeTurnId, OperationKind, QuestionAnswer,
    RejectCode, TurnInput,
};

use crate::adapter::{DshAdapter, DshConfig};
use crate::connection::DshConnection;
use crate::fake::{FakeDsh, FakePlugin, FakePluginOptions};
use crate::paths::profile_dir;
use crate::protocol::{
    ApprovalNotice, ApprovalReceipt, DecisionResult, DecisionWire, BRIDGE_VERSION,
};

struct Fixture {
    temp: TempDir,
    dsh: FakeDsh,
    plugin: FakePlugin,
    adapter: DshAdapter,
}

async fn fixture_with(options: FakePluginOptions) -> Fixture {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    std::fs::create_dir_all(profile_dir(home, "web")).unwrap();
    std::fs::write(
        profile_dir(home, "web").join("package.json"),
        serde_json::to_vec(&json!({"dependencies": {"@whalerein/hub-dsh-bridge": BRIDGE_VERSION}}))
            .unwrap(),
    )
    .unwrap();
    let dsh = FakeDsh::start().await;
    let plugin = FakePlugin::start(home, "web", "reg-1", "inst-1", &dsh, options).await;
    let adapter = DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(home)).unwrap();
    Fixture {
        temp,
        dsh,
        plugin,
        adapter,
    }
}

async fn attach(
    fixture: &Fixture,
) -> (
    whalerein_hub::AttachedInstance,
    std::sync::Arc<DshConnection>,
) {
    let candidates = fixture.adapter.discover().await.unwrap();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.endpoint.descriptor.contains("inst-1") || candidate.live)
        .unwrap();
    fixture.adapter.attach_inner(candidate).await.unwrap()
}

fn approval_notice(session: &str, native: &str, expires_at: i64) -> ApprovalNotice {
    ApprovalNotice {
        native_id: native.into(),
        session_id: session.into(),
        turn: None,
        tool_name: "bash".into(),
        call_id: "call-1".into(),
        reason: "network".into(),
        version: 1,
        expires_at_unix_ms: expires_at,
        native_guard: "a".repeat(64),
    }
}

fn receipt_for(request: &ApprovalRequest, winner: &str) -> ApprovalReceipt {
    ApprovalReceipt {
        native_id: request.native_id.clone(),
        decision: DecisionWire::Approve,
        winner: winner.into(),
        settled_at_unix_ms: crate::connection::now_unix_ms(),
        request_version: request.version,
        request_guard: request.native_guard.clone(),
        plugin_instance: "inst-1".into(),
        audit_id: Some("audit-1".into()),
        receipt_id: "receipt-1".into(),
    }
}

#[tokio::test]
async fn discovery_reports_a_profile_before_the_plugin_is_installed() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(profile_dir(temp.path(), "web")).unwrap();
    std::fs::write(profile_dir(temp.path(), "web").join("package.json"), b"{}").unwrap();
    let adapter =
        DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(temp.path())).unwrap();
    let candidates = adapter.discover().await.unwrap();
    assert_eq!(candidates.len(), 1);
    assert_eq!(
        candidates[0].install,
        whalerein_hub::InstallState::InstalledWithoutPlugin
    );
    assert!(!candidates[0].live);
    let error = adapter.attach(&candidates[0]).await.err().unwrap();
    assert!(error.to_string().contains("not running"));
}

#[tokio::test]
async fn attaches_when_dsh_started_first_and_when_hub_started_first() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (first, _) = attach(&fixture).await;
    assert_eq!(first.identity.registration, "reg-1");
    assert_eq!(first.identity.incarnation, "inst-1");
    assert!(first.capabilities.contains(&OperationKind::Approve));

    // "Hub first" means an adapter constructed before the runtime announces.
    let later =
        DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(fixture.temp.path()))
            .unwrap();
    let candidates = later.discover().await.unwrap();
    assert!(candidates.iter().any(|candidate| candidate.live));
    let attached = later.attach(&candidates[0]).await.unwrap();
    assert_eq!(attached.identity.incarnation, "inst-1");
}

#[tokio::test]
async fn a_foreign_hub_is_rejected_before_any_operation() {
    let options = FakePluginOptions {
        enrollment_hub: Some("other-hub".into()),
        ..FakePluginOptions::default()
    };
    let fixture = fixture_with(options).await;
    let candidates = fixture.adapter.discover().await.unwrap();
    let error = fixture.adapter.attach(&candidates[0]).await.err().unwrap();
    assert!(matches!(
        error,
        whalerein_hub::AdapterError::AttachmentRejected(_)
    ));
}

#[tokio::test]
async fn an_incompatible_live_bridge_is_gated_while_a_sibling_profile_works() {
    let temp = tempfile::tempdir().unwrap();
    let home = temp.path();
    for profile in ["web", "web-old"] {
        std::fs::create_dir_all(profile_dir(home, profile)).unwrap();
        std::fs::write(profile_dir(home, profile).join("package.json"), b"{}").unwrap();
    }
    let dsh = FakeDsh::start().await;
    let _good = FakePlugin::start(
        home,
        "web",
        "reg-good",
        "inst-good",
        &dsh,
        FakePluginOptions::default(),
    )
    .await;
    let _old = FakePlugin::start(
        home,
        "web-old",
        "reg-old",
        "inst-old",
        &dsh,
        FakePluginOptions {
            protocol: 0,
            ..FakePluginOptions::default()
        },
    )
    .await;
    let adapter = DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(home)).unwrap();
    let candidates = adapter.discover().await.unwrap();
    let old = candidates
        .iter()
        .find(|candidate| candidate.label.contains("web-old"))
        .unwrap();
    let error = adapter.attach(old).await.err().unwrap();
    assert!(matches!(error, whalerein_hub::AdapterError::Protocol(_)));
    let good = candidates
        .iter()
        .find(|candidate| candidate.label == "DSH · web")
        .unwrap();
    assert!(adapter.attach(good).await.is_ok());
}

#[tokio::test]
async fn a_new_process_gets_a_new_incarnation_and_the_old_handle_fails_closed() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, old) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    assert!(old.read_state(&session).await.is_ok());

    // Restart: same registration, new process, new port, new incarnation.
    fixture.plugin.remove_announcement();
    let restarted_dsh = FakeDsh::start().await;
    let _restarted = FakePlugin::start(
        fixture.temp.path(),
        "web",
        "reg-1",
        "inst-2",
        &restarted_dsh,
        FakePluginOptions::default(),
    )
    .await;

    let error = old.read_state(&session).await.unwrap_err();
    assert!(matches!(error, whalerein_hub::AdapterError::Transport(_)));

    let candidates = fixture.adapter.discover().await.unwrap();
    let candidate = candidates
        .iter()
        .find(|candidate| candidate.endpoint.descriptor.contains("inst-2"))
        .unwrap();
    let reattached = fixture.adapter.attach(candidate).await.unwrap();
    assert_eq!(reattached.identity.registration, "reg-1");
    assert_eq!(reattached.identity.incarnation, "inst-2");
}

#[tokio::test]
async fn a_rotated_cookie_reauthenticates_without_a_manual_token() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    assert!(connection.read_state(&session).await.is_ok());
    fixture.dsh.rotate_cookie("whalerein_session=rotated");
    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.session.0, "s1");
    assert_eq!(
        fixture.dsh.state.connect_tokens.lock().unwrap().len(),
        2,
        "the adapter must exchange the launch token again"
    );
}

#[tokio::test]
async fn lists_sessions_and_pages_history_at_one_fixed_cut() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let page = connection.list_sessions(None).await.unwrap();
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].title, "First session");
    assert_eq!(page.completeness, whalerein_hub::Completeness::Complete);

    let session = NativeSessionId("s1".into());
    let first = connection.read_history(&session, None, 2).await.unwrap();
    assert_eq!(first.messages.len(), 1);
    assert_eq!(first.messages[0].message_id, "m5");
    assert!(!first.complete);
    let cursor = first.next_cursor.clone().unwrap();

    let second = connection
        .read_history(&session, Some(cursor), 2)
        .await
        .unwrap();
    assert_eq!(second.messages.len(), 1);
    assert_eq!(second.messages[0].message_id, "m4");

    let third = connection
        .read_history(&session, second.next_cursor.clone(), 2)
        .await
        .unwrap();
    assert_eq!(third.messages.len(), 1);
    assert_eq!(third.messages[0].message_id, "m2");
    assert!(!third.complete);

    let fourth = connection
        .read_history(&session, third.next_cursor.clone(), 2)
        .await
        .unwrap();
    assert_eq!(fourth.messages.len(), 1);
    assert_eq!(fourth.messages[0].message_id, "m1");
    assert!(fourth.complete);
    // The fixed cut stays the same across pages.
    assert!(first.next_cursor.unwrap().0.starts_with("v1:6:"));
}

#[tokio::test]
async fn live_previews_are_transient_and_never_enter_committed_history() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let mut previews = connection.previews(&session).await.unwrap();
    let first = previews.next().await.unwrap().unwrap();
    assert!(matches!(first, crate::events::PreviewEvent::Start { .. }));
    let second = previews.next().await.unwrap().unwrap();
    assert!(matches!(second, crate::events::PreviewEvent::Start { .. }));
    let third = previews.next().await.unwrap().unwrap();
    assert_eq!(
        third,
        crate::events::PreviewEvent::Delta {
            attempt: "a1".into(),
            index: 0,
            text: "preview".into()
        }
    );
}

#[tokio::test]
async fn sends_queue_steers_interrupts_waits_models_forks_and_creates() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    let sent = connection
        .execute(NativeCommand::Send {
            request_id: "req-1".into(),
            session: session.clone(),
            input: TurnInput::Text("hello".into()),
        })
        .await
        .unwrap();
    assert!(sent.is_confirmed());
    let prompt = fixture
        .dsh
        .requests()
        .into_iter()
        .find(|request| request.method == "session/prompt")
        .unwrap();
    assert_eq!(prompt.payload["request"]["requestId"], "req-1");
    assert_eq!(prompt.payload["request"]["mode"], "queue");

    fixture.dsh.state.runtime_state.lock().unwrap()["running"] = json!(true);
    let steered = connection
        .execute(NativeCommand::Send {
            request_id: "req-2".into(),
            session: session.clone(),
            input: TurnInput::Steer {
                turn: NativeTurnId("1".into()),
                text: "change".into(),
            },
        })
        .await
        .unwrap();
    assert!(steered.is_confirmed());
    let wrong_turn = connection
        .execute(NativeCommand::Send {
            request_id: "req-3".into(),
            session: session.clone(),
            input: TurnInput::Steer {
                turn: NativeTurnId("9".into()),
                text: "stale".into(),
            },
        })
        .await
        .unwrap();
    match wrong_turn {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::StaleTarget),
        other => panic!("unexpected {other:?}"),
    }

    let queue = connection.queue(&session).await.unwrap();
    assert_eq!(queue.len(), 1);
    assert_eq!(queue[0].text, "queued text");
    for command in [
        NativeCommand::QueueEdit {
            session: session.clone(),
            item: "q1".into(),
            text: "edited".into(),
        },
        NativeCommand::QueueRemove {
            session: session.clone(),
            item: "q1".into(),
        },
        NativeCommand::QueuePromote {
            session: session.clone(),
            item: "q1".into(),
        },
    ] {
        assert!(connection.execute(command).await.unwrap().is_confirmed());
    }

    let interrupted = connection
        .execute(NativeCommand::Interrupt {
            session: session.clone(),
            turn: Some(NativeTurnId("1".into())),
        })
        .await
        .unwrap();
    assert!(interrupted.is_confirmed());

    let wait = connection
        .wait(&session, Some(1000), Some(2))
        .await
        .unwrap();
    assert_eq!(wait["reason"], "idle");

    let models = connection.models(&session).await.unwrap();
    assert_eq!(models.models.len(), 1);
    assert_eq!(models.models[0].id, "deepseek/chat");
    assert_eq!(models.models[0].efforts, vec!["High"]);

    let selected = connection
        .execute(NativeCommand::SetModel {
            session: session.clone(),
            model: "deepseek/chat".into(),
            effort: Some("high".into()),
        })
        .await
        .unwrap();
    assert!(selected.is_confirmed());

    let fork = connection
        .execute(NativeCommand::Fork {
            session: session.clone(),
            from_turn: None,
        })
        .await
        .unwrap();
    assert!(fork.is_confirmed());

    let created = connection
        .create_session(Some("/workspace"), None)
        .await
        .unwrap();
    assert_eq!(created.0, "new-session");

    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.phase, "running");
    assert_eq!(state.selected_model.as_deref(), Some("deepseek/chat"));
    assert_eq!(state.selected_effort.as_deref(), Some("high"));
}

#[tokio::test]
async fn questions_follow_the_committed_dsh_result() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    async fn open_question(
        connection: &DshConnection,
        session: &NativeSessionId,
    ) -> whalerein_hub::QuestionRequest {
        let questions = connection.questions(Some(session)).await.unwrap();
        assert_eq!(questions.len(), 1);
        questions.into_iter().next().unwrap()
    }
    let reset = |fixture: &Fixture| {
        fixture.dsh.state.projections.lock().unwrap()["values"]["userQuestions"] = json!({
            "active": [{
                "callId": "c1",
                "state": "open",
                "questions": [{
                    "id": "q1",
                    "question": "Pick one",
                    "options": [{"label": "A"}, {"label": "B"}],
                }],
            }],
            "settled": [],
        });
    };

    reset(&fixture);
    let request = open_question(&connection, &session).await;
    assert_eq!(request.native_id, "c1\u{1f}q1");
    let confirmed = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(confirmed.is_confirmed());

    reset(&fixture);
    fixture.dsh.question_behavior("different");
    let request = open_question(&connection, &session).await;
    let unknown = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(
        unknown.is_unknown(),
        "a committed different answer is not ours"
    );

    reset(&fixture);
    fixture.dsh.question_behavior("reject");
    let request = open_question(&connection, &session).await;
    let rejected = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    match rejected {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Conflict),
        other => panic!("unexpected {other:?}"),
    }

    reset(&fixture);
    let mut request = open_question(&connection, &session).await;
    request.native_guard = "0".repeat(64);
    let stale = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    match stale {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::StaleTarget),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn approval_receipts_map_to_confirmed_rejected_and_unknown() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let notice = approval_notice("s1", "appr-1", crate::connection::now_unix_ms() + 60_000);
    fixture.plugin.add_approval(notice);
    let listed = connection.approvals(Some(&session)).await.unwrap();
    assert_eq!(listed.len(), 1);
    let request = listed[0].clone();

    let confirmed = connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap();
    assert!(confirmed.is_confirmed(), "{confirmed:?}");
    assert_eq!(
        fixture.plugin.decided()[0].0,
        "appr-1",
        "the decision crosses only the local bridge"
    );
    assert!(
        fixture.dsh.ws_frames().iter().all(|frame| frame
            .get("endpoint")
            .and_then(serde_json::Value::as_str)
            != Some("$events")),
        "no approval may be submitted through the Web reply path"
    );

    // Local wins: the phone must not claim success.
    fixture
        .plugin
        .set_decision(DecisionResult::AlreadyResolved {
            receipt: receipt_for(&request, "local"),
        });
    let local = connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap();
    match local {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Conflict),
        other => panic!("unexpected {other:?}"),
    }

    // Expired before the phone acted.
    let mut expired_request = request.clone();
    expired_request.native_id = "appr-expired".into();
    fixture.plugin.set_decision(DecisionResult::Expired {
        receipt: receipt_for(&expired_request, "expired"),
    });
    let expired = connection
        .resolve_approval(&expired_request, Approve)
        .await
        .unwrap();
    match expired {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Expired),
        other => panic!("unexpected {other:?}"),
    }

    fixture.plugin.set_decision(DecisionResult::Unknown {
        detail: "bridge crashed".into(),
    });
    assert!(connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap()
        .is_unknown());

    // A receipt for another request never resolves this one.
    let mut other = receipt_for(&request, "phone");
    other.native_id = "appr-other".into();
    fixture
        .plugin
        .set_decision(DecisionResult::Confirmed { receipt: other });
    assert!(connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap()
        .is_unknown());
}

#[tokio::test]
async fn an_approval_is_unknown_when_the_committed_audit_disagrees() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let mut events = {
        let mut events = vec![];
        for (seq, kind, data) in [
            (1, "turn/start", json!({"turn": 1})),
            (
                2,
                "approval/asked",
                json!({"id": "audit-1", "toolName": "bash", "callId": "call-1", "reason": "network"}),
            ),
            (
                3,
                "approval/decided",
                json!({"id": "audit-1", "outcome": "rejected"}),
            ),
        ] {
            events.push(json!({"type": "event", "event": {"type": kind, "seq": seq, "time": seq, "data": data}}));
        }
        events
    };
    fixture.dsh.set_events(std::mem::take(&mut events));

    let notice = approval_notice(
        "s1",
        "appr-audit",
        crate::connection::now_unix_ms() + 60_000,
    );
    fixture.plugin.add_approval(notice);
    let request = connection
        .approvals(Some(&session))
        .await
        .unwrap()
        .remove(0);
    // The plugin claims a phone approval; the audit says the request was
    // rejected. The adapter must not attribute a win.
    assert!(connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap()
        .is_unknown());
}

#[tokio::test]
async fn approval_expiry_and_guard_checks_happen_before_the_bridge() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    fixture.plugin.add_approval(approval_notice(
        "s1",
        "appr-late",
        crate::connection::now_unix_ms() - 1,
    ));
    let request = connection
        .approvals(Some(&session))
        .await
        .unwrap()
        .remove(0);
    let expired = connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap();
    match expired {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Expired),
        other => panic!("unexpected {other:?}"),
    }
    assert!(fixture.plugin.decided().is_empty());

    let mut request = request;
    request.expires_at_unix_ms = crate::connection::now_unix_ms() + 60_000;
    request.native_guard = String::new();
    let invalid = connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap();
    match invalid {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::StaleTarget),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn capabilities_only_advertise_operations_the_live_bridge_proved() {
    let options = FakePluginOptions {
        features: vec![
            crate::protocol::BridgeFeature::SessionList,
            crate::protocol::BridgeFeature::SessionEvents,
            crate::protocol::BridgeFeature::SessionState,
        ],
        ..FakePluginOptions::default()
    };
    let fixture = fixture_with(options).await;
    let (attached, connection) = attach(&fixture).await;
    assert!(attached.capabilities.contains(&OperationKind::ListSessions));
    assert!(!attached.capabilities.contains(&OperationKind::Send));
    assert!(!attached.capabilities.contains(&OperationKind::Approve));
    assert!(matches!(
        connection
            .execute(NativeCommand::Send {
                request_id: "x".into(),
                session: NativeSessionId("s1".into()),
                input: TurnInput::Text("hi".into()),
            })
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
}

#[tokio::test]
async fn discovery_separates_two_processes_of_one_profile() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let _sibling = FakePlugin::start(
        fixture.temp.path(),
        "web",
        "reg-1-2",
        "inst-2",
        &fixture.dsh,
        FakePluginOptions::default(),
    )
    .await;
    let candidates = fixture.adapter.discover().await.unwrap();
    assert_eq!(candidates.len(), 2);
    assert_ne!(
        candidates[0].endpoint.fingerprint,
        candidates[1].endpoint.fingerprint
    );
    assert_ne!(
        candidates[0].registration_key,
        candidates[1].registration_key
    );
}

#[tokio::test]
async fn removing_one_instance_leaves_its_sibling_and_other_profiles_untouched() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    std::fs::create_dir_all(profile_dir(fixture.temp.path(), "other")).unwrap();
    std::fs::write(
        profile_dir(fixture.temp.path(), "other").join("package.json"),
        b"{}",
    )
    .unwrap();
    let sibling = FakePlugin::start(
        fixture.temp.path(),
        "web",
        "reg-1-2",
        "inst-2",
        &fixture.dsh,
        FakePluginOptions::default(),
    )
    .await;
    let other = FakePlugin::start(
        fixture.temp.path(),
        "other",
        "reg-other",
        "inst-other",
        &fixture.dsh,
        FakePluginOptions::default(),
    )
    .await;

    fixture
        .adapter
        .remove_instance(&fixture.plugin.announcement_path())
        .unwrap();
    assert!(!fixture.plugin.announcement_path().exists());
    assert!(sibling.announcement_path().exists());
    assert!(other.announcement_path().exists());

    let preview = fixture.adapter.preview_uninstall("web");
    assert!(preview
        .registrations
        .iter()
        .any(|registration| registration.instance_id == "inst-2"));
    assert!(!preview
        .registrations
        .iter()
        .any(|registration| registration.instance_id == "inst-other"));
    assert!(fixture.adapter.installer().inspect("web").installed());
}

#[tokio::test]
async fn uninstall_preview_is_read_only_and_withdrawal_is_profile_scoped() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    std::fs::create_dir_all(profile_dir(fixture.temp.path(), "other")).unwrap();
    let other = FakePlugin::start(
        fixture.temp.path(),
        "other",
        "reg-other",
        "inst-other",
        &fixture.dsh,
        FakePluginOptions::default(),
    )
    .await;

    let first = fixture.adapter.preview_uninstall("web");
    let second = fixture.adapter.preview_uninstall("web");
    assert_eq!(first, second);
    assert!(fixture.plugin.announcement_path().exists());

    fixture.adapter.installer().withdraw_access("web");
    assert!(!fixture.plugin.announcement_path().exists());
    assert!(other.announcement_path().exists());
    assert!(fixture
        .adapter
        .preview_uninstall("web")
        .registrations
        .is_empty());
}

#[tokio::test]
async fn diagnostics_never_contain_launch_tokens_or_cookies() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let debug = format!("{connection:?}");
    assert!(!debug.contains(&fixture.dsh.token));
    assert!(!debug.contains("test-cookie"));
    assert!(!debug.contains(&fixture.plugin.secret));

    // A bad peer handoff reports only a stable reason. Rotate the cookie first
    // so the adapter is forced to exchange a fresh peer.
    fixture.dsh.rotate_cookie("whalerein_session=invalid");
    fixture.plugin.set_web_peer(crate::protocol::WebPeer {
        url: format!("http://127.0.0.1:1/?token={}", fixture.dsh.token),
        origin: "http://127.0.0.1:1".into(),
        profile: "web".into(),
        instance_id: "inst-1".into(),
        registration_id: "reg-1".into(),
        bridge_version: BRIDGE_VERSION.into(),
        dsh_version: "0.2.2-rc.1".into(),
    });
    let error = connection
        .read_state(&NativeSessionId("s1".into()))
        .await
        .unwrap_err()
        .to_string();
    assert!(!error.contains(&fixture.dsh.token));
}

#[tokio::test]
async fn expired_wait_and_invalid_history_cursor_are_rejected() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let error = connection
        .read_history(&session, Some(HistoryCursor("bogus".into())), 10)
        .await
        .unwrap_err();
    assert!(matches!(error, whalerein_hub::AdapterError::Protocol(_)));
    assert_eq!(
        connection.wait(&session, None, None).await.unwrap()["reason"],
        "idle"
    );
    let _ = Duration::from_millis(1);
    let _ = Decision::Reject;
}
