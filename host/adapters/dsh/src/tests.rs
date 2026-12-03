//! Adapter tests against in-process fake DSH Web and fake plugin endpoints.

use std::time::Duration;

use serde_json::json;
use tempfile::TempDir;

use whalerein_hub::{
    AgentAdapter, AgentConnection, ApprovalRequest, CreateRequest, Decision, Decision::Approve,
    ExecutionOutcome, HistoryCursor, Interests, NativeAttachmentRef, NativeCommand,
    NativeSessionId, NativeTurnId, OperationKind, QuestionAnswer, RejectCode, SourceEvent,
    TurnInput,
};

use crate::adapter::{DshAdapter, DshConfig};
use crate::connection::DshConnection;
use crate::fake::{FakeDsh, FakePlugin, FakePluginOptions};
use crate::paths::profile_dir;
use crate::protocol::{
    ApprovalNotice, ApprovalReceipt, DecisionResult, DecisionWire, BRIDGE_VERSION,
};

#[cfg(unix)]
#[path = "../../codex/tests/support/mod.rs"]
mod codex_fixture;

fn hub_with_dsh(
    state: &std::path::Path,
    home: &std::path::Path,
) -> std::sync::Arc<whalerein_hub::Hub> {
    use std::sync::Arc;
    use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

    let hub = Hub::open(HubConfig::new(state)).unwrap();
    if hub.authority().is_none() {
        hub.set_authority(
            AuthorityId::cloud("fixture", "workspace").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
    }
    hub.register_adapter(Arc::new(
        DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(home)).unwrap(),
    ))
    .unwrap();
    hub
}

fn fixture_device(hub: &whalerein_hub::Hub) -> whalerein_hub::DeviceId {
    let device = whalerein_hub::DeviceId::parse("fixture-phone").unwrap();
    hub.admit_cloud_device(
        &device,
        whalerein_hub::PublicKeyRef::from_public_key(&[9; 32]),
        whalerein_hub::Rights::FULL,
    )
    .unwrap();
    device
}

fn install_fixture_profile(home: &std::path::Path, profile: &str) {
    let root = profile_dir(home, profile);
    std::fs::create_dir_all(&root).unwrap();
    std::fs::write(
        root.join("package.json"),
        serde_json::to_vec(&json!({"dependencies": {"@whalerein/hub-dsh-bridge": BRIDGE_VERSION}}))
            .unwrap(),
    )
    .unwrap();
    crate::paths::persist_agent_key(&root).unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn agent_identity_three_connectors_route_creation_to_each_agent() {
    use std::sync::Arc;
    use whalerein_hub::{
        OperationPayload, OperationTarget, PublicSessionId, ReceiptState, RoutedOperation,
        CURRENT_PROTOCOL_VERSION,
    };
    use whalerein_hub_codex::{CodexAdapter, CodexAdapterConfig, ExternalEndpoint};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("dsh");
    let hub = hub_with_dsh(&temp.path().join("hub"), &home);
    install_fixture_profile(&home, "web");
    install_fixture_profile(&home, "ops");
    let web = FakeDsh::start().await;
    let ops = FakeDsh::start().await;
    let _web_bridge = FakePlugin::start(
        &home,
        "web",
        "web-reg",
        "web-process",
        &web,
        FakePluginOptions::default(),
    )
    .await;
    let _ops_bridge = FakePlugin::start(
        &home,
        "ops",
        "ops-reg",
        "ops-process",
        &ops,
        FakePluginOptions::default(),
    )
    .await;

    let codex_home = temp.path().join("codex-profile");
    std::fs::create_dir_all(&codex_home).unwrap();
    let codex_home = codex_home.canonicalize().unwrap();
    let codex_store = codex_fixture::FakeStore::new(&codex_home);
    let codex =
        codex_fixture::FakeServer::start_at(codex_store.clone(), temp.path().join("codex.sock"))
            .await;
    let adapter = CodexAdapter::new(CodexAdapterConfig {
        binary: Some(temp.path().join("unused-codex-binary")),
        data_root: Some(temp.path().join("unused-managed-root")),
        externals: vec![ExternalEndpoint {
            label: "Studio Mac".into(),
            descriptor: format!("unix:{}", temp.path().join("codex.sock").display()),
            data_root: codex_home,
            store_id: None,
            opt_in: false,
            expected_account: Some("fixture@example.com".into()),
        }],
        ..Default::default()
    });
    hub.register_adapter(Arc::new(adapter)).unwrap();

    let device = fixture_device(&hub);
    for source in hub
        .discover()
        .await
        .unwrap()
        .into_iter()
        .filter(|source| source.candidate.live)
    {
        let agent = hub.attach(&source).await.unwrap();
        hub.set_checked(&agent.public_id, true).unwrap();
    }
    let catalog = hub.catalog(&device).unwrap();
    let names = catalog
        .instances
        .iter()
        .map(|agent| agent.label.as_str())
        .collect::<Vec<_>>();
    assert_eq!(names, ["Codex · Studio Mac", "DSH · ops", "DSH · web"]);
    assert_eq!(hub.shared_agent_count().unwrap(), 3);
    let mut sessions = Vec::new();
    for (index, agent) in catalog.instances.iter().enumerate() {
        let result = hub
            .dispatch(
                &device,
                RoutedOperation {
                    operation_id: format!("new-session-{index}"),
                    protocol_version: CURRENT_PROTOCOL_VERSION,
                    target: OperationTarget::Instance(agent.public_id.clone()),
                    kind: OperationKind::CreateSession,
                    payload: OperationPayload::Create {
                        cwd: Some(temp.path().to_str().unwrap().into()),
                        workspace: None,
                        preset: None,
                    },
                    deadline_ms: 5_000,
                },
            )
            .await
            .unwrap();
        assert_eq!(
            result.state,
            ReceiptState::Confirmed,
            "{}: {:?}",
            agent.label,
            result.detail
        );
        let receipt = result.result.unwrap();
        assert_eq!(receipt["agent_id"], agent.public_id);
        let session = PublicSessionId::from_hex(receipt["session_id"].as_str().unwrap()).unwrap();
        assert_eq!(
            hub.session_agent_id(&session).as_deref(),
            Some(agent.public_id.as_str())
        );
        sessions.push(session);
    }
    assert!(sessions[0] != sessions[1] && sessions[1] != sessions[2] && sessions[0] != sessions[2]);
    for dsh in [&web, &ops] {
        assert_eq!(
            dsh.state
                .requests
                .lock()
                .unwrap()
                .iter()
                .filter(|request| request.method == "session/create")
                .count(),
            1
        );
    }
    assert_eq!(codex_store.threads.lock().await.len(), 1);
    codex.shutdown().await;
}

#[tokio::test]
async fn agent_identity_dsh_bridge_and_hub_restart_then_dual_launch() {
    use whalerein_hub::{Availability, CatalogSelection};

    let temp = tempfile::tempdir().unwrap();
    let home = temp.path().join("dsh");
    let state = temp.path().join("hub");
    install_fixture_profile(&home, "web");
    let first_dsh = FakeDsh::start().await;
    let first_bridge = FakePlugin::start(
        &home,
        "web",
        "reg-old",
        "process-old",
        &first_dsh,
        FakePluginOptions::default(),
    )
    .await;
    let hub = hub_with_dsh(&state, &home);
    let device = fixture_device(&hub);
    let source = hub.discover().await.unwrap().remove(0);
    let first = hub.attach(&source).await.unwrap();
    assert_eq!(first.label, "DSH · web");
    hub.set_checked(&first.public_id, true).unwrap();
    hub.close();
    drop(hub);

    let hub = hub_with_dsh(&state, &home);
    let source = hub.discover().await.unwrap().remove(0);
    let reopened = hub.attach(&source).await.unwrap();
    assert_eq!(reopened.public_id, first.public_id);
    assert_eq!(reopened.label, first.label);
    assert!(reopened.checked);

    first_bridge.remove_announcement();
    first_bridge.cut_connections();
    let restarted_dsh = FakeDsh::start().await;
    assert_ne!(first_dsh.addr.port(), restarted_dsh.addr.port());
    let restarted_bridge = FakePlugin::start(
        &home,
        "web",
        "reg-new",
        "process-new",
        &restarted_dsh,
        FakePluginOptions::default(),
    )
    .await;
    let replacement = hub.discover().await.unwrap().remove(0);
    assert_ne!(
        replacement.candidate.endpoint.fingerprint,
        source.candidate.endpoint.fingerprint
    );
    assert_eq!(replacement.candidate.agent_key, source.candidate.agent_key);
    let restarted = hub.attach(&replacement).await.unwrap();
    assert_eq!(restarted.public_id, first.public_id);
    assert_eq!(restarted.label, first.label);
    assert_eq!(restarted.availability, Availability::Online);

    let sibling_dsh = FakeDsh::start().await;
    let _sibling_bridge = FakePlugin::start(
        &home,
        "web",
        "reg-sibling",
        "process-sibling",
        &sibling_dsh,
        FakePluginOptions::default(),
    )
    .await;
    let sibling = hub
        .discover()
        .await
        .unwrap()
        .into_iter()
        .find(|source| source.candidate.instance_id.as_deref() == Some("process-sibling"))
        .unwrap();
    assert_eq!(sibling.candidate.agent_key, replacement.candidate.agent_key);
    let conflicted = hub.attach(&sibling).await.unwrap();
    assert_eq!(conflicted.public_id, first.public_id);
    assert_eq!(conflicted.availability, Availability::Conflict);
    let paused = hub.catalog(&device).unwrap();
    assert_eq!(paused.instances.len(), 1);
    assert_eq!(paused.selection, CatalogSelection::Unavailable);
    assert!(paused.instances[0].conflict);

    restarted_bridge.remove_announcement();
    restarted_bridge.cut_connections();
    hub.resolve_agent_conflict(&first.public_id).await.unwrap();
    let restored = hub.catalog(&device).unwrap();
    assert_eq!(restored.instances[0].label, first.label);
    assert_eq!(
        restored.instances[0].current_instance_id.as_deref(),
        Some("process-sibling")
    );
    assert_eq!(
        restored.selection,
        CatalogSelection::Single(first.public_id)
    );
}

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
async fn discovery_does_not_report_an_inactive_profile() {
    let temp = tempfile::tempdir().unwrap();
    std::fs::create_dir_all(profile_dir(temp.path(), "web")).unwrap();
    std::fs::write(profile_dir(temp.path(), "web").join("package.json"), b"{}").unwrap();
    let adapter =
        DshAdapter::new(DshConfig::new("hub-a", "/bundle").with_dsh_home(temp.path())).unwrap();
    assert!(adapter.discover().await.unwrap().is_empty());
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

    let with_image = connection
        .execute(NativeCommand::Send {
            request_id: "req-image".into(),
            session: session.clone(),
            input: TurnInput::WithImages {
                text: "look".into(),
                images: vec![whalerein_hub::InputImage {
                    media_type: "image/png".into(),
                    name: "a.png".into(),
                    data: vec![1, 2, 3],
                }],
            },
        })
        .await
        .unwrap();
    assert!(with_image.is_confirmed());
    let prompt = fixture
        .dsh
        .requests()
        .into_iter()
        .find(|request| request.payload["request"]["requestId"] == "req-image")
        .unwrap();
    assert_eq!(prompt.payload["request"]["content"][1]["type"], "image");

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
    assert_eq!(queue.entries.len(), 1);
    assert_eq!(queue.entries[0].text, "");
    assert!(matches!(
        &queue.entries[0].blocks[0],
        whalerein_hub::HistoryBlock::Notice(notice)
            if notice.summary.as_deref() == Some("Content is unavailable in this projection")
    ));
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

#[tokio::test]
async fn watch_delivers_committed_history_and_a_scoped_gap() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let mut watch = connection
        .watch(
            &NativeSessionId("s1".into()),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();
    let mut batches = Vec::new();
    let mut gap = None;
    loop {
        let Some(event) = tokio::time::timeout(Duration::from_secs(2), watch.events.recv())
            .await
            .unwrap()
        else {
            break;
        };
        match event {
            SourceEvent::HistoryBatch {
                messages, cursor, ..
            } => {
                assert_eq!(cursor.0, "seq:7");
                batches.extend(messages);
            }
            SourceEvent::Gap { reason, .. } => {
                gap = Some(reason);
                break;
            }
            SourceEvent::Live { .. } => {}
            other => panic!("unexpected {other:?}"),
        }
    }
    assert_eq!(batches.len(), 1);
    assert_eq!(batches[0].message_id, "m3");
    assert!(gap.unwrap().contains("follow stream ended"));
}

#[tokio::test]
async fn watch_keeps_delivering_approvals_after_an_idle_period() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    // A quiet live session must not end the follow stream while approvals are
    // silent; only the approval channel's idle window elapses.
    fixture.dsh.hold_follow_open(true);
    let (_attached, connection) = attach(&fixture).await;
    let mut watch = connection
        .watch(
            &NativeSessionId("s1".into()),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();
    // Stay silent past one full bridge read timeout. Approvals are expected to
    // keep flowing after it, because an idle window is not a channel close.
    tokio::time::sleep(crate::channel::READ_TIMEOUT + Duration::from_millis(500)).await;
    fixture
        .plugin
        .add_approval(approval_notice("s1", "native-idle", 0));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, watch.events.recv())
            .await
            .expect("approvals stopped after an idle period")
            .expect("watch closed after an idle period");
        match event {
            SourceEvent::ApprovalRequested(request) => {
                assert_eq!(request.native_id, "native-idle");
                return;
            }
            SourceEvent::Gap { reason, .. } => panic!("unexpected gap: {reason}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn watch_resubscribes_after_the_bridge_drops_the_approval_channel() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    fixture.dsh.hold_follow_open(true);
    let (_attached, connection) = attach(&fixture).await;
    let mut watch = connection
        .watch(
            &NativeSessionId("s1".into()),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();
    // Give the subscription time to establish, then drop every bridge socket.
    // The bridge process keeps running and announcing, exactly like a channel
    // reset, so the watch must reattach instead of disabling approvals.
    tokio::time::sleep(Duration::from_millis(100)).await;
    fixture.plugin.cut_connections();
    tokio::time::sleep(Duration::from_millis(500)).await;
    fixture
        .plugin
        .add_approval(approval_notice("s1", "native-recovered", 0));

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    loop {
        let event = tokio::time::timeout_at(deadline, watch.events.recv())
            .await
            .expect("the watch did not resubscribe to approvals")
            .expect("watch closed instead of resubscribing");
        match event {
            SourceEvent::ApprovalRequested(request) => {
                assert_eq!(request.native_id, "native-recovered");
                return;
            }
            SourceEvent::Gap { reason, .. } => panic!("unexpected gap: {reason}"),
            _ => {}
        }
    }
}

#[tokio::test]
async fn dropping_a_watch_stops_follow_reopens() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let watch = connection
        .watch(
            &NativeSessionId("s1".into()),
            Interests {
                conversation: true,
                questions: true,
                approvals: true,
            },
        )
        .await
        .unwrap();
    // The fake ends each follow stream, so the live task is in its reopen loop.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while fixture.dsh.follow_opens() < 2 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the live watch never opened its follow stream"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    drop(watch);
    // Allow one in-flight reopen to settle before sampling the counter.
    tokio::time::sleep(Duration::from_millis(700)).await;
    let settled = fixture.dsh.follow_opens();
    tokio::time::sleep(Duration::from_millis(700)).await;
    assert_eq!(
        fixture.dsh.follow_opens(),
        settled,
        "a dropped watch must detach and stop reopening follow streams"
    );
}

#[tokio::test]
async fn commands_fail_closed_after_the_bridge_is_gone() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    // The announcement disappears; the cached Web peer could still dispatch.
    fixture.plugin.remove_announcement();
    let dispatched = fixture.dsh.requests().len();

    let rejected_stale = |outcome: ExecutionOutcome| match outcome {
        ExecutionOutcome::Rejected { code, detail } => {
            assert_eq!(code, RejectCode::StaleTarget, "unexpected detail: {detail}");
        }
        other => panic!("a stale bridge must reject the command, got {other:?}"),
    };

    rejected_stale(
        connection
            .execute(NativeCommand::Send {
                request_id: "r1".into(),
                session: session.clone(),
                input: TurnInput::Text("hello".into()),
            })
            .await
            .unwrap(),
    );
    rejected_stale(
        connection
            .execute(NativeCommand::Interrupt {
                session: session.clone(),
                turn: None,
            })
            .await
            .unwrap(),
    );
    rejected_stale(
        connection
            .execute(NativeCommand::Fork {
                session: session.clone(),
                from_turn: None,
            })
            .await
            .unwrap(),
    );
    rejected_stale(
        connection
            .execute(NativeCommand::SetModel {
                session: session.clone(),
                model: "deepseek/chat".into(),
                effort: None,
            })
            .await
            .unwrap(),
    );
    // Queue mutations read the queue first, which is fenced by the unary path.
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
        match connection.execute(command).await {
            Err(whalerein_hub::AdapterError::Transport(_)) => {}
            other => panic!("a stale bridge must fail closed, got {other:?}"),
        }
    }
    assert_eq!(
        fixture.dsh.requests().len(),
        dispatched,
        "a mutation dispatched on a stale bridge incarnation"
    );
}

#[tokio::test]
async fn withdrawing_one_profile_keeps_a_sibling_profile_with_a_shared_prefix() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let home = fixture.temp.path();
    std::fs::create_dir_all(profile_dir(home, "web-old")).unwrap();
    let sibling = FakePlugin::start(
        home,
        "web-old",
        "reg-old",
        "inst-old",
        &fixture.dsh,
        FakePluginOptions::default(),
    )
    .await;
    let instances = crate::paths::instances_dir(home);
    // Durable records: `web` records a registration directory, `web-old` its own.
    for (profile, registration) in [("web", "web-base"), ("web-old", "web-old-base")] {
        std::fs::write(
            instances.join(format!("{profile}-registration.json")),
            serde_json::to_vec(&json!({
                "profile": profile,
                "base": registration,
                "slot": 1,
                "registration_id": registration,
            }))
            .unwrap(),
        )
        .unwrap();
        std::fs::create_dir_all(instances.join(registration)).unwrap();
    }

    fixture.adapter.installer().withdraw_access("web");

    assert!(!fixture.plugin.announcement_path().exists());
    assert!(!instances.join("web-inst-1.secret").exists());
    assert!(!instances.join("web-registration.json").exists());
    assert!(!instances.join("web-base").exists());
    // The sibling shares the `web` prefix but owns every one of its artifacts.
    assert!(sibling.announcement_path().exists());
    assert!(instances.join("web-old-inst-old.secret").exists());
    assert!(instances.join("web-old-registration.json").exists());
    assert!(instances.join("web-old-base").exists());
    assert!(fixture
        .adapter
        .preview_uninstall("web-old")
        .registrations
        .iter()
        .any(|registration| registration.live && registration.instance_id == "inst-old"));
}

#[tokio::test]
async fn commands_reject_invalid_inputs_before_dispatch() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    let rejected = |outcome: ExecutionOutcome, code: RejectCode| match outcome {
        ExecutionOutcome::Rejected { code: actual, .. } => assert_eq!(actual, code),
        other => panic!("unexpected {other:?}"),
    };

    rejected(
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("   ".into()),
            })
            .await
            .unwrap(),
        RejectCode::InvalidRequest,
    );
    rejected(
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Steer {
                    turn: NativeTurnId("nope".into()),
                    text: "x".into(),
                },
            })
            .await
            .unwrap(),
        RejectCode::InvalidRequest,
    );
    rejected(
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Steer {
                    turn: NativeTurnId("9".into()),
                    text: "x".into(),
                },
            })
            .await
            .unwrap(),
        RejectCode::StaleTarget,
    );
    rejected(
        connection
            .execute(NativeCommand::Interrupt {
                session: session.clone(),
                turn: Some(NativeTurnId("9".into())),
            })
            .await
            .unwrap(),
        RejectCode::StaleTarget,
    );
    assert!(matches!(
        connection
            .execute(NativeCommand::Fork {
                session: session.clone(),
                from_turn: Some(NativeTurnId("abc".into())),
            })
            .await
            .unwrap_err(),
        whalerein_hub::AdapterError::Internal(_)
    ));
    rejected(
        connection
            .execute(NativeCommand::SetModel {
                session: session.clone(),
                model: "chat".into(),
                effort: None,
            })
            .await
            .unwrap(),
        RejectCode::InvalidRequest,
    );
    rejected(
        connection
            .execute(NativeCommand::QueueEdit {
                session: session.clone(),
                item: "q1".into(),
                text: " ".into(),
            })
            .await
            .unwrap(),
        RejectCode::InvalidRequest,
    );
    for command in [
        NativeCommand::QueueEdit {
            session: session.clone(),
            item: "gone".into(),
            text: "x".into(),
        },
        NativeCommand::QueueRemove {
            session: session.clone(),
            item: "gone".into(),
        },
        NativeCommand::QueuePromote {
            session: session.clone(),
            item: "gone".into(),
        },
    ] {
        rejected(
            connection.execute(command).await.unwrap(),
            RejectCode::NotFound,
        );
    }
    assert!(matches!(
        connection
            .execute(NativeCommand::QueueList {
                session: session.clone(),
            })
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection
            .execute(NativeCommand::AttachmentOpen {
                session: session.clone(),
                attachment: "a".into(),
            })
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
}

#[tokio::test]
async fn attachment_open_forwards_the_full_native_reference() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    let image = connection
        .open_attachment(
            &session,
            &NativeAttachmentRef {
                attachment_id: "sha256:abc".into(),
                media_type: "image/png".into(),
                width: Some(640),
                height: Some(480),
                bytes: Some(2048),
                name: Some("shot.png".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(image.size, 2048);
    assert_eq!(image.media_type, "image/png");

    let file = connection
        .open_attachment(
            &session,
            &NativeAttachmentRef {
                attachment_id: "sha256:def".into(),
                media_type: "text/plain".into(),
                width: None,
                height: None,
                bytes: Some(5),
                name: Some("note.txt".into()),
            },
        )
        .await
        .unwrap();
    assert_eq!(file.size, 5);
    assert_eq!(file.name, "note.txt");

    let recorded = fixture.plugin.attachment_opens();
    assert_eq!(recorded.len(), 2);
    assert_eq!(recorded[0]["attachmentId"], "sha256:abc");
    assert_eq!(recorded[0]["mediaType"], "image/png");
    assert_eq!(recorded[0]["width"], 640);
    assert_eq!(recorded[0]["height"], 480);
    assert_eq!(recorded[0]["bytes"], 2048);
    assert_eq!(recorded[0]["name"], "shot.png");
    assert_eq!(recorded[1]["attachmentId"], "sha256:def");
    assert_eq!(recorded[1]["bytes"], 5);
    assert_eq!(recorded[1]["name"], "note.txt");
    assert!(recorded[1].get("width").is_none());
    assert!(recorded[1].get("height").is_none());
}

#[tokio::test]
async fn explicit_source_rejections_are_typed() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    fixture
        .dsh
        .set_result("session/prompt", json!({"accepted": false}));
    match connection
        .execute(NativeCommand::Send {
            request_id: "r".into(),
            session: session.clone(),
            input: TurnInput::Text("hi".into()),
        })
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Conflict),
        other => panic!("unexpected {other:?}"),
    }

    fixture
        .dsh
        .set_result("session/cancel", json!({"accepted": false}));
    match connection
        .execute(NativeCommand::Interrupt {
            session: session.clone(),
            turn: None,
        })
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Conflict),
        other => panic!("unexpected {other:?}"),
    }

    fixture
        .dsh
        .set_result("session/updateQueue", json!({"accepted": false}));
    match connection
        .execute(NativeCommand::QueueRemove {
            session: session.clone(),
            item: "q1".into(),
        })
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Conflict),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn source_rpc_errors_map_to_host_rejections() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    for (code, expected) in [
        ("session/not-found", RejectCode::NotFound),
        ("session/steer-unavailable", RejectCode::Conflict),
        ("session/agent-busy", RejectCode::Busy),
        ("session/model-unavailable", RejectCode::InvalidRequest),
        ("session/migration-required", RejectCode::Unsupported),
        ("remote-access/denied", RejectCode::ScopeDenied),
        ("gateway/peer-disposed", RejectCode::Expired),
        ("something/else", RejectCode::Internal),
    ] {
        fixture.dsh.fail_rpc("session/prompt", code, "boom");
        match connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Text("hi".into()),
            })
            .await
            .unwrap()
        {
            ExecutionOutcome::Rejected { code: actual, .. } => {
                assert_eq!(actual, expected, "{code}")
            }
            other => panic!("unexpected {other:?}"),
        }
    }
}

#[tokio::test]
async fn question_answers_check_identity_expiry_and_options() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let reset = |fixture: &Fixture| {
        fixture.dsh.state.projections.lock().unwrap()["values"]["userQuestions"] = json!({
            "active": [{
                "callId": "c1",
                "state": "open",
                "questions": [
                    {"id": "q1", "question": "one", "options": [{"label": "A"}, {"label": "B"}]},
                    {"id": "q2", "question": "two", "options": [{"label": "A"}, {"label": "B"}]},
                ],
            }],
            "settled": [],
        });
    };

    reset(&fixture);
    let request = connection
        .questions(Some(&session))
        .await
        .unwrap()
        .into_iter()
        .find(|request| request.native_id.ends_with("q2"))
        .unwrap();

    let mut malformed = request.clone();
    malformed.native_id = "no-separator".into();
    match connection
        .answer_question(
            &malformed,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::StaleTarget),
        other => panic!("unexpected {other:?}"),
    }

    let mut expired = request.clone();
    expired.expires_at_unix_ms = crate::connection::now_unix_ms() - 1;
    match connection
        .answer_question(
            &expired,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::Expired),
        other => panic!("unexpected {other:?}"),
    }

    match connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["Z".into()],
                free_text: None,
            },
        )
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::InvalidRequest),
        other => panic!("unexpected {other:?}"),
    }

    // Answering the second item of a batch keeps the first item as a skip.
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
    assert!(confirmed.is_confirmed(), "{confirmed:?}");
    let committed = fixture
        .dsh
        .requests()
        .into_iter()
        .rev()
        .find(|request| request.method == "userQuestions/answer")
        .unwrap();
    let answers = committed.payload["answer"]["answers"].as_array().unwrap();
    assert_eq!(answers.len(), 2);
    assert_eq!(answers[0]["id"], "q1");
    assert_eq!(answers[0]["selected"], json!([]));
    assert_eq!(answers[1]["id"], "q2");

    reset(&fixture);
    fixture.plugin.state.approvals.lock().unwrap().clear();
    fixture.dsh.state.projections.lock().unwrap()["values"]["userQuestions"] =
        json!({"active": [], "settled": []});
    match connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::NotFound),
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn questions_scan_every_session_when_none_is_named() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    fixture.dsh.state.projections.lock().unwrap()["values"]["userQuestions"] = json!({
        "active": [{"callId": "c1", "state": "open", "questions": [{"id": "q1", "question": "pick"}]}],
        "settled": [],
    });
    let all = connection.questions(None).await.unwrap();
    assert_eq!(all.len(), 1);
    assert_eq!(all[0].native_id, "c1\u{1f}q1");
    let filtered = connection
        .questions(Some(&NativeSessionId("missing".into())))
        .await
        .unwrap();
    assert_eq!(filtered.len(), 1);

    fixture.dsh.state.projections.lock().unwrap()["values"]
        .as_object_mut()
        .unwrap()
        .remove("userQuestions");
    assert!(connection.questions(None).await.unwrap().is_empty());

    fixture.dsh.set_result(
        "session/projections",
        json!({"kind": "sequenced", "values": {"userQuestions": 5}}),
    );
    assert!(matches!(
        connection
            .questions(Some(&NativeSessionId("s1".into())))
            .await
            .unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn a_question_that_never_commits_is_unknown() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    fixture.dsh.state.projections.lock().unwrap()["values"]["userQuestions"] = json!({
        "active": [{"callId": "c1", "state": "open", "questions": [{"id": "q1", "question": "pick", "options": [{"label": "A"}]}]}],
        "settled": [],
    });
    fixture.dsh.question_behavior("no-commit");
    let request = connection
        .questions(Some(&session))
        .await
        .unwrap()
        .remove(0);
    let outcome = connection
        .answer_question(
            &request,
            QuestionAnswer {
                selected: vec!["A".into()],
                free_text: None,
            },
        )
        .await
        .unwrap();
    assert!(outcome.is_unknown(), "{outcome:?}");
}

#[tokio::test]
async fn runtime_state_reports_each_phase_and_model_selection() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    {
        let mut state = fixture.dsh.state.runtime_state.lock().unwrap();
        state["active"] = json!(false);
        state["running"] = json!(false);
    }
    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.phase, "inactive");

    {
        let mut state = fixture.dsh.state.runtime_state.lock().unwrap();
        state["active"] = json!(true);
        state["running"] = json!(false);
    }
    assert_eq!(connection.read_state(&session).await.unwrap().phase, "idle");

    fixture.dsh.state.projections.lock().unwrap()["values"]["modelSelection"] = json!({
        "lastUsed": {"model": "chat"}
    });
    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.selected_model.as_deref(), Some("chat"));
    assert_eq!(state.selected_effort, None);

    fixture.dsh.state.projections.lock().unwrap()["values"]
        .as_object_mut()
        .unwrap()
        .remove("modelSelection");
    let state = connection.read_state(&session).await.unwrap();
    assert_eq!(state.selected_model, None);
    assert_eq!(state.selected_effort, None);
}

#[tokio::test]
async fn model_catalogs_tolerate_sparse_metadata() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    *fixture.dsh.state.catalog.lock().unwrap() = json!({
        "groups": [
            {"id": "a", "models": [{"id": "m"}]},
            {"id": "b", "name": "B", "models": [
                {"id": "n", "name": "N", "reasoning": {"efforts": [{"id": "low"}], "defaultEffort": "low"}}
            ]},
        ],
    });
    let catalog = connection
        .models(&NativeSessionId("s1".into()))
        .await
        .unwrap();
    assert_eq!(catalog.models[0].id, "a/m");
    assert_eq!(catalog.models[0].label, "m");
    assert!(catalog.models[0].efforts.is_empty());
    assert_eq!(catalog.models[0].default_effort, None);
    assert_eq!(catalog.models[1].label, "N");
    assert_eq!(catalog.models[1].efforts, vec!["low"]);
    assert_eq!(catalog.models[1].default_effort.as_deref(), Some("low"));

    fixture
        .dsh
        .set_result("session/modelCatalog", json!({"groups": 5}));
    assert!(matches!(
        connection
            .models(&NativeSessionId("s1".into()))
            .await
            .unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn queue_and_event_payloads_are_validated() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());

    fixture.dsh.set_result("session/state", json!({"queue": 5}));
    assert!(matches!(
        connection.queue(&session).await.unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));

    fixture
        .dsh
        .set_result("session/events", json!({"records": "bad"}));
    assert!(matches!(
        connection
            .read_history(&session, None, 10)
            .await
            .unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));
    assert!(matches!(
        connection
            .execute(NativeCommand::Send {
                request_id: "r".into(),
                session: session.clone(),
                input: TurnInput::Steer {
                    turn: NativeTurnId("1".into()),
                    text: "x".into(),
                },
            })
            .await
            .unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn history_limits_are_clamped_and_cursors_are_short_circuited() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    let page = connection
        .list_sessions(Some("cursor".into()))
        .await
        .unwrap();
    assert!(page.sessions.is_empty());
    assert_eq!(page.completeness, whalerein_hub::Completeness::Complete);

    connection.read_history(&session, None, 0).await.unwrap();
    connection
        .read_history(&session, None, 10_000)
        .await
        .unwrap();
    let limits: Vec<u64> = fixture
        .dsh
        .requests()
        .into_iter()
        .filter(|request| request.method == "session/events")
        .map(|request| request.payload["request"]["maxMessages"].as_u64().unwrap())
        .collect();
    assert_eq!(limits, vec![1, 500]);
}

#[tokio::test]
async fn sessions_can_be_created_with_optional_fields() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let created = connection
        .create_session(Some("/workspace"), Some("fast"))
        .await
        .unwrap();
    assert_eq!(created.0, "new-session");
    let request = fixture
        .dsh
        .requests()
        .into_iter()
        .find(|request| request.method == "session/create")
        .unwrap();
    assert_eq!(request.payload["request"]["cwd"], "/workspace");
    assert_eq!(request.payload["request"]["agentPreset"], "fast");

    let created = AgentConnection::create_session(
        connection.as_ref(),
        CreateRequest {
            request_id: "req".into(),
            cwd: Some("/other".into()),
            workspace: None,
            preset: None,
        },
    )
    .await
    .unwrap();
    assert_eq!(created.native_id.0, "new-session");
    assert!(created.title.is_empty());

    fixture.dsh.set_result("session/create", json!({}));
    assert!(matches!(
        connection.create_session(None, None).await.unwrap_err(),
        whalerein_hub::AdapterError::Protocol(_)
    ));
}

#[tokio::test]
async fn command_calls_reauthenticate_once_after_a_cookie_rotation() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    fixture.dsh.rotate_cookie("whalerein_session=rotated");
    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "r".into(),
            session: NativeSessionId("s1".into()),
            input: TurnInput::Text("hi".into()),
        })
        .await
        .unwrap();
    assert!(outcome.is_confirmed());
    assert_eq!(fixture.dsh.state.connect_tokens.lock().unwrap().len(), 2);
}

#[tokio::test]
async fn command_calls_report_unknown_when_the_web_peer_vanishes() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    // The bridge still announces, but the cached cookie was rotated and the
    // only reachable Web peer hands back a dead loopback address. The retry
    // after the 401 cannot establish a new peer, so the outcome stays unknown.
    fixture.dsh.rotate_cookie("whalerein_session=rotated");
    fixture.plugin.set_web_peer(crate::protocol::WebPeer {
        url: "http://127.0.0.1:1/?token=dead".into(),
        origin: "http://127.0.0.1:1".into(),
        profile: "web".into(),
        instance_id: "inst-1".into(),
        registration_id: "reg-1".into(),
        bridge_version: BRIDGE_VERSION.into(),
        dsh_version: "0.2.2-rc.1".into(),
    });
    let outcome = connection
        .execute(NativeCommand::Send {
            request_id: "r".into(),
            session: NativeSessionId("s1".into()),
            input: TurnInput::Text("hi".into()),
        })
        .await
        .unwrap();
    match outcome {
        ExecutionOutcome::Unknown { detail } => {
            assert!(detail.contains("Web peer call failed"))
        }
        other => panic!("unexpected {other:?}"),
    }
}

#[tokio::test]
async fn approvals_validate_versions_expiry_and_guard_length() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    fixture.plugin.add_approval(approval_notice(
        "s1",
        "appr-invalid",
        crate::connection::now_unix_ms() + 60_000,
    ));
    let request = connection
        .approvals(Some(&session))
        .await
        .unwrap()
        .remove(0);

    let mut no_version = request.clone();
    no_version.version = 0;
    match connection
        .resolve_approval(&no_version, Approve)
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::InvalidRequest),
        other => panic!("unexpected {other:?}"),
    }

    let mut no_expiry = request.clone();
    no_expiry.expires_at_unix_ms = 0;
    match connection
        .resolve_approval(&no_expiry, Approve)
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::InvalidRequest),
        other => panic!("unexpected {other:?}"),
    }

    let mut long_guard = request.clone();
    long_guard.native_guard = "a".repeat(257);
    match connection
        .resolve_approval(&long_guard, Approve)
        .await
        .unwrap()
    {
        ExecutionOutcome::Rejected { code, .. } => assert_eq!(code, RejectCode::StaleTarget),
        other => panic!("unexpected {other:?}"),
    }

    assert_eq!(connection.approvals(None).await.unwrap().len(), 1);
    let other_session = NativeSessionId("other".into());
    assert!(connection
        .approvals(Some(&other_session))
        .await
        .unwrap()
        .is_empty());
}

#[tokio::test]
async fn approval_receipts_must_carry_an_audit_and_plausible_time() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    fixture.plugin.add_approval(approval_notice(
        "s1",
        "appr-edge",
        crate::connection::now_unix_ms() + 60_000,
    ));
    let request = connection
        .approvals(Some(&session))
        .await
        .unwrap()
        .remove(0);

    let mut receipt = receipt_for(&request, "phone");
    receipt.audit_id = None;
    fixture
        .plugin
        .set_decision(DecisionResult::Confirmed { receipt });
    assert!(connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap()
        .is_unknown());

    let mut receipt = receipt_for(&request, "phone");
    receipt.settled_at_unix_ms = crate::connection::now_unix_ms() + 120_000;
    fixture
        .plugin
        .set_decision(DecisionResult::Confirmed { receipt });
    assert!(connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap()
        .is_unknown());
}

#[tokio::test]
async fn a_reject_decision_reconciles_with_the_rejected_audit() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    fixture.dsh.set_events(vec![json!({
        "type": "event",
        "event": {
            "type": "approval/decided",
            "seq": 1,
            "time": 1,
            "data": {"id": "audit-1", "outcome": "rejected"},
        },
    })]);
    fixture.plugin.add_approval(approval_notice(
        "s1",
        "appr-reject",
        crate::connection::now_unix_ms() + 60_000,
    ));
    let request = connection
        .approvals(Some(&NativeSessionId("s1".into())))
        .await
        .unwrap()
        .remove(0);
    let outcome = connection
        .resolve_approval(&request, Decision::Reject)
        .await
        .unwrap();
    assert!(outcome.is_confirmed(), "{outcome:?}");
    assert_eq!(fixture.plugin.decided()[0].3, DecisionWire::Reject);
}

#[tokio::test]
async fn an_unreachable_approval_bridge_is_unknown() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    fixture.plugin.add_approval(approval_notice(
        "s1",
        "appr-gone",
        crate::connection::now_unix_ms() + 60_000,
    ));
    let request = connection
        .approvals(Some(&NativeSessionId("s1".into())))
        .await
        .unwrap()
        .remove(0);
    fixture.plugin.remove_announcement();
    let outcome = connection
        .resolve_approval(&request, Approve)
        .await
        .unwrap();
    assert!(outcome.is_unknown(), "{outcome:?}");
}

#[tokio::test]
async fn unsupported_operations_are_rejected_before_any_source_call() {
    let options = FakePluginOptions {
        features: vec![
            crate::protocol::BridgeFeature::SessionList,
            crate::protocol::BridgeFeature::SessionEvents,
            crate::protocol::BridgeFeature::SessionState,
        ],
        ..FakePluginOptions::default()
    };
    let fixture = fixture_with(options).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    assert!(matches!(
        connection.previews(&session).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection
            .watch(
                &session,
                Interests {
                    conversation: true,
                    questions: false,
                    approvals: false,
                },
            )
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection.models(&session).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection.queue(&session).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection.approvals(None).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection.questions(Some(&session)).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    let request = ApprovalRequest {
        native_id: "n".into(),
        session: session.clone(),
        turn: None,
        tool_name: "bash".into(),
        call_id: "c".into(),
        reason: "r".into(),
        version: 1,
        expires_at_unix_ms: crate::connection::now_unix_ms() + 1_000,
        native_guard: "g".into(),
    };
    assert!(matches!(
        connection.resolve_approval(&request, Approve).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    let question = whalerein_hub::QuestionRequest {
        native_id: "c\u{1f}q".into(),
        session: session.clone(),
        turn: None,
        prompt: "?".into(),
        options: vec![],
        allows_free_text: true,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: 0,
        native_guard: "g".into(),
    };
    assert!(matches!(
        connection
            .answer_question(
                &question,
                QuestionAnswer {
                    selected: vec![],
                    free_text: None,
                }
            )
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection
            .execute(NativeCommand::Interrupt {
                session: session.clone(),
                turn: None,
            })
            .await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
    assert!(matches!(
        connection.create_session(None, None).await,
        Err(whalerein_hub::AdapterError::Unsupported)
    ));
}

#[tokio::test]
async fn previews_require_a_live_announcement() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    let session = NativeSessionId("s1".into());
    fixture.plugin.remove_announcement();
    assert!(matches!(
        connection.previews(&session).await,
        Err(whalerein_hub::AdapterError::Transport(_))
    ));
}

#[tokio::test]
async fn connection_accessors_expose_only_stable_versions() {
    let fixture = fixture_with(FakePluginOptions::default()).await;
    let (_attached, connection) = attach(&fixture).await;
    assert_eq!(connection.profile(), "web");
    assert_eq!(connection.bridge_version(), BRIDGE_VERSION);
    assert_eq!(connection.dsh_version(), "0.2.2-rc.1");
}
