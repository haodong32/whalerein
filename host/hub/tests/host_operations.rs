mod common;

use std::sync::Arc;
use std::time::Duration;

use async_trait::async_trait;
use whalerein_hub::{
    AdapterError, AgentAdapter, AgentCandidate, AttachedInstance, Availability, Decision, DeviceId,
    Gate, Hub, HubConfig, HubError, OperationKind, OperationPayload, OperationTarget, ReceiptState,
    Rights, RoutedEvent, RoutedOperation, ServiceMode, SourceEvent, SyntheticAdapter,
    SyntheticInstanceSpec,
};

use common::*;

#[tokio::test]
async fn agent_conflict_closes_idle_watches_and_never_merges_native_sessions() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("run-a", "Web", "endpoint-a", isolated_store())
            .with_create()
            .with_session(session(
                "colliding-native-id",
                "First process",
                true,
                true,
                None,
            )),
        SyntheticInstanceSpec::new("run-b", "Web", "endpoint-b", isolated_store())
            .with_create()
            .with_session(session(
                "colliding-native-id",
                "Second process",
                true,
                true,
                None,
            )),
    ])
    .await;
    fixture.adapter.set_incarnation("run-b", "inc-2");
    let first = attach_shared(&fixture, "run-a").await;
    let phone = device(PHONE);
    let original = session_id(&fixture.hub.sessions(&phone, &first.public_id).unwrap());
    let mut watch = fixture.hub.watch(&phone, &original).await.unwrap();
    let mut sibling = fixture.adapter.candidate("run-b").unwrap();
    sibling.agent_key = fixture.adapter.candidate("run-a").unwrap().agent_key;
    let duplicate = fixture
        .hub
        .attach_candidate(PRODUCT, &sibling)
        .await
        .unwrap();
    assert_eq!(first.public_id, duplicate.public_id);
    let catalog = fixture.hub.catalog(&phone).unwrap();
    assert_eq!(catalog.instances.len(), 1);
    assert!(catalog.instances[0].conflict);
    assert!(!catalog.instances[0].connected);
    assert_eq!(
        catalog.selection,
        whalerein_hub::CatalogSelection::Unavailable
    );
    let gap = tokio::time::timeout(Duration::from_secs(2), watch.events.recv())
        .await
        .unwrap();
    assert!(matches!(gap, Some(RoutedEvent::Gap { reason, .. }) if reason == "agent_conflict"));

    fixture.adapter.set_incarnation("run-a", "closed");
    fixture
        .hub
        .resolve_agent_conflict(&first.public_id)
        .await
        .unwrap();
    fixture
        .hub
        .refresh_inventory(&first.public_id)
        .await
        .unwrap();
    let ready = fixture.hub.catalog(&phone).unwrap();
    assert_eq!(
        ready.selection,
        whalerein_hub::CatalogSelection::Single(first.public_id.clone())
    );
    let survivor = fixture.hub.sessions(&phone, &first.public_id).unwrap();
    assert_eq!(survivor.sessions[0].title, "Second process");
    assert_ne!(survivor.sessions[0].session_id, original);
    assert_eq!(
        fixture
            .hub
            .session_agent_id(&survivor.sessions[0].session_id),
        Some(first.public_id)
    );
}

#[tokio::test]
async fn every_routed_operation_reaches_the_adapter_and_returns_typed_results() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_models()
    .with_session(session("native-a", "A", true, true, None))
    .with_history(history_messages(2))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let routine = [
        read_op(&session, "op-read"),
        op(
            "op-state",
            OperationTarget::Session(session.clone()),
            OperationKind::ReadState,
            OperationPayload::None,
        ),
        models_op(&session, "op-models"),
        op(
            "op-queue",
            OperationTarget::Session(session.clone()),
            OperationKind::QueueList,
            OperationPayload::QueueList,
        ),
        send_op(&session, "hello", "op-send"),
        op(
            "op-steer",
            OperationTarget::Session(session.clone()),
            OperationKind::Send,
            OperationPayload::Steer {
                turn: "turn-1".into(),
                text: "steer".into(),
            },
        ),
        interrupt_op(&session, "op-interrupt"),
        fork_op(&session, "op-fork"),
        op(
            "op-model",
            OperationTarget::Session(session.clone()),
            OperationKind::SetModel,
            OperationPayload::SetModel {
                model: "m".into(),
                effort: Some("high".into()),
                instance_id: None,
            },
        ),
        op(
            "op-queue-edit",
            OperationTarget::Session(session.clone()),
            OperationKind::QueueEdit,
            OperationPayload::QueueEdit {
                item: "item-1".into(),
                text: "edited".into(),
            },
        ),
        op(
            "op-queue-remove",
            OperationTarget::Session(session.clone()),
            OperationKind::QueueRemove,
            OperationPayload::QueueRemove {
                item: "item-1".into(),
            },
        ),
        op(
            "op-queue-promote",
            OperationTarget::Session(session.clone()),
            OperationKind::QueuePromote,
            OperationPayload::QueuePromote {
                item: "item-1".into(),
            },
        ),
        op(
            "op-list-sessions",
            OperationTarget::Instance(instance.public_id.clone()),
            OperationKind::ListSessions,
            OperationPayload::None,
        ),
        op(
            "op-list-instances",
            OperationTarget::Instance(instance.public_id.clone()),
            OperationKind::ListInstances,
            OperationPayload::None,
        ),
    ];
    for operation in routine {
        let receipt = fixture
            .hub
            .dispatch(&device(PHONE), operation.clone())
            .await
            .expect("routed");
        assert_eq!(
            receipt.state,
            ReceiptState::Confirmed,
            "operation {operation:?} failed"
        );
    }
    assert_eq!(fixture.adapter.execute_count("reg-a"), 8);

    let history = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-read-again"))
        .await
        .expect("history");
    assert_eq!(
        history
            .result
            .as_ref()
            .and_then(|value| value.get("messages"))
            .and_then(|value| value.as_array())
            .map(Vec::len),
        Some(3)
    );
    let models = fixture
        .hub
        .dispatch(&device(PHONE), models_op(&session, "op-models-again"))
        .await
        .expect("models");
    let catalog: whalerein_hub::ModelCatalog =
        serde_json::from_value(models.result.expect("model catalog")).unwrap();
    assert_eq!(catalog.groups.len(), 1);
    assert_eq!(catalog.groups[0].id, "synthetic");
    assert_eq!(catalog.groups[0].models[0].id, "synthetic-model");
    let sessions = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-list-sessions-again",
                OperationTarget::Instance(instance.public_id.clone()),
                OperationKind::ListSessions,
                OperationPayload::None,
            ),
        )
        .await
        .expect("sessions");
    assert_eq!(
        sessions
            .result
            .as_ref()
            .and_then(|value| value.get("sessions"))
            .and_then(|value| value.as_array())
            .map(Vec::len),
        Some(2)
    );
    let instances = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-list-instances-again",
                OperationTarget::Instance(instance.public_id.clone()),
                OperationKind::ListInstances,
                OperationPayload::None,
            ),
        )
        .await
        .expect("instances");
    assert_eq!(
        instances
            .result
            .as_ref()
            .and_then(|value| value.get("instances"))
            .and_then(|value| value.as_array())
            .map(Vec::len),
        Some(1)
    );

    let opened = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_open_op(&session, "attachment-1", "op-open"),
        )
        .await
        .expect("open");
    assert_eq!(opened.state, ReceiptState::Confirmed);
    let handle = opened
        .result
        .as_ref()
        .and_then(|value| value.get("handle"))
        .and_then(|value| value.as_str())
        .expect("handle")
        .to_string();
    assert_eq!(
        fixture
            .hub
            .dispatch(
                &device(PHONE),
                attachment_pull_op(&session, &handle, 0, 8, "op-pull"),
            )
            .await
            .expect("pull")
            .state,
        ReceiptState::Confirmed
    );
    let recovered = fixture
        .hub
        .recover(&device(PHONE), "op-open")
        .expect("recover")
        .expect("receipt");
    assert_eq!(
        recovered
            .result
            .as_ref()
            .and_then(|value| value.get("handle"))
            .and_then(|value| value.as_str()),
        Some(handle.as_str())
    );
    assert_eq!(
        fixture
            .hub
            .dispatch(
                &device(PHONE),
                attachment_close_op(&session, &handle, "op-close"),
            )
            .await
            .expect("close")
            .state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn watch_maps_every_committed_source_event_to_public_ids() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))
    .with_approval(approval_fixture("approval-1", "native-a", "guard-1"))
    .with_question(question_fixture("question-1", "native-a", "q-guard"))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;

    fixture.adapter.emit(
        "reg-a",
        SourceEvent::SessionUpserted(common::session("native-a", "Renamed", true, true, None)),
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::SessionUpserted { title, .. }) if title == "Renamed"
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            from: None,
            messages: history_messages(1),
            cursor: whalerein_hub::HistoryCursor("c1".into()),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::HistoryBatch { .. })
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryReset {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            reason: "reconnect".into(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::HistoryReset { .. })
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QueueChanged {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            entries: Vec::new(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::QueueChanged { .. })
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalRequested(approval_fixture("approval-1", "native-a", "guard-1")),
    );
    let approval = next_approval(&mut events).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalResolved {
            native_id: "approval-1".into(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::ApprovalResolved { approval: resolved }) if resolved == approval.approval_id
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-a", "q-guard")),
    );
    let question = next_question(&mut events).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionResolved {
            native_id: "question-1".into(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::QuestionResolved { question: resolved }) if resolved == question.question_id
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::Gap {
            scope: "scope".into(),
            reason: "overflow".into(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::Gap { .. })
    ));
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::SessionWithdrawn {
            native_id: whalerein_hub::NativeSessionId("native-a".into()),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::SessionWithdrawn { .. })
    ));
    // Events for another session never leak into this watch.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("other-native".into()),
            from: None,
            messages: history_messages(1),
            cursor: whalerein_hub::HistoryCursor("other".into()),
        },
    );
    assert!(next_event(&mut events, Duration::from_millis(100))
        .await
        .is_none());

    fixture
        .hub
        .mark_offline(&instance.public_id)
        .expect("offline");
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::Gap {
            scope: "scope".into(),
            reason: "late".into(),
        },
    );
    match next_event(&mut events, Duration::from_secs(1)).await {
        Some(RoutedEvent::Gap { reason, .. }) => assert_eq!(reason, "unshared"),
        None => {}
        other => panic!("unexpected event after offline: {other:?}"),
    }
}

#[tokio::test]
async fn owner_projection_and_debug_surfaces_are_available_without_a_device() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    assert_eq!(hub.service_status().mode, None);
    assert!(hub.owner_catalog().is_err());
    assert!(hub.attach_state("missing").is_none());
    assert!(!format!("{:?}", hub.config()).contains(dir.path().to_string_lossy().as_ref()));
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("authority");
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))]));
    hub.register_adapter(adapter.clone()).expect("adapter");
    let source = hub.discover().await.expect("discover").remove(0);
    assert!(!format!("{source:?}").contains("fp-a"));
    let instance = hub.attach(&source).await.expect("attach");
    hub.set_checked(&instance.public_id, true).expect("check");
    hub.refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert_eq!(
        hub.owner_sessions(&instance.public_id)
            .expect("owner sessions")
            .sessions
            .len(),
        1
    );
    assert_eq!(
        hub.attach_state(&instance.public_id),
        Some(Availability::Online)
    );
    let owner_session = session_id(
        &hub.owner_sessions(&instance.public_id)
            .expect("owner sessions"),
    );
    // Owner projection is local-only; a device watch still needs a grant.
    assert!(hub.watch(&device(PHONE), &owner_session).await.is_err());
}

#[tokio::test]
async fn discovery_and_attachment_failures_are_typed_and_do_not_leak_paths() {
    struct FailingAdapter {
        key: &'static str,
    }

    #[async_trait]
    impl AgentAdapter for FailingAdapter {
        fn product_key(&self) -> &'static str {
            self.key
        }
        async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
            Err(AdapterError::Transport("offline".into()))
        }
        async fn attach(
            &self,
            _candidate: &AgentCandidate,
        ) -> Result<AttachedInstance, AdapterError> {
            Err(AdapterError::Transport("offline".into()))
        }
    }

    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("authority");
    hub.register_adapter(Arc::new(FailingAdapter { key: "failing" }))
        .expect("failing adapter");
    assert!(hub.discover().await.is_err());
    assert!(hub
        .attach_candidate(
            "unknown",
            &SyntheticInstanceSpec::new("reg-a", "A", "fp-a", isolated_store()).candidate()
        )
        .await
        .is_err());
    hub.register_adapter(Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new("reg-a", "A", "fp-a", isolated_store())
            .with_session(session("native-a", "A", true, true, None)),
    ])))
    .expect("synthetic");
    let source = hub
        .discover()
        .await
        .expect("discover")
        .into_iter()
        .find(|source| source.product_key == "synthetic")
        .expect("synthetic source");
    let instance = hub.attach(&source).await.expect("attach");
    let mut missing = source.candidate.clone();
    missing.endpoint.fingerprint = "missing".into();
    assert!(hub.attach_candidate(PRODUCT, &missing).await.is_err());
    assert!(hub
        .dispatch(
            &device(PHONE),
            RoutedOperation {
                operation_id: String::new(),
                protocol_version: whalerein_hub::CURRENT_PROTOCOL_VERSION,
                target: OperationTarget::Instance(instance.public_id.clone()),
                kind: OperationKind::ListSessions,
                payload: OperationPayload::None,
                deadline_ms: 10,
            },
        )
        .await
        .is_err());
    assert!(hub.recover(&device(PHONE), "").is_err());
    assert!(matches!(
        Hub::open(HubConfig {
            state_dir: dir.path().to_path_buf(),
            protocol_version: whalerein_hub::CURRENT_PROTOCOL_VERSION + 1,
        }),
        Err(HubError::ProtocolMismatch { .. })
    ));
}

#[tokio::test]
async fn rights_and_lookup_errors_are_typed_before_native_dispatch() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    fixture
        .hub
        .admit_cloud_device(
            &device("reader"),
            key("reader"),
            Rights {
                read: true,
                ..Rights::NONE
            },
        )
        .expect("reader");
    assert!(matches!(
        fixture.hub.watch(&device("reader"), &session).await,
        Err(HubError::RightDenied)
    ));
    assert!(matches!(
        fixture.hub.sessions(&device(PHONE), "missing-instance"),
        Err(HubError::InstanceNotFound)
    ));
    assert!(matches!(
        fixture
            .hub
            .watch(
                &device(PHONE),
                &whalerein_hub::PublicSessionId::from_hex("0".repeat(32)).expect("id")
            )
            .await,
        Err(HubError::SessionNotFound)
    ));
    let mismatch = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-mismatch",
                OperationTarget::Session(session.clone()),
                OperationKind::Send,
                OperationPayload::None,
            ),
        )
        .await;
    assert!(mismatch.is_err());
    let missing_session = fixture
        .hub
        .dispatch(
            &device(PHONE),
            op(
                "op-instance-send",
                OperationTarget::Instance(instance.public_id.clone()),
                OperationKind::Send,
                OperationPayload::SendText {
                    text: "hello".into(),
                    images: Vec::new(),
                },
            ),
        )
        .await
        .expect("denied");
    assert_eq!(missing_session.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    let grant = fixture
        .hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("grant");
    assert!(fixture
        .hub
        .revoke_grant(&grant.grant_id, "owner")
        .expect("revoke"));
    let denied = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-revoked"))
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    let _ = (Decision::Approve, DeviceId::parse("x").expect("x"));
}

#[tokio::test]
async fn live_preview_events_route_to_the_session_watcher() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-live",
        "Live",
        "fp-live",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-live", "Live", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-live").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    fixture.adapter.emit(
        "reg-live",
        SourceEvent::Live {
            session: whalerein_hub::NativeSessionId("native-live".into()),
            attempt: "attempt-1".into(),
            update: whalerein_hub::LiveUpdate::Delta {
                block_id: "reasoning-0".into(),
                kind: whalerein_hub::LiveBlockKind::Reasoning,
                text: "think".into(),
            },
        },
    );
    let event = next_event(&mut events, Duration::from_secs(2))
        .await
        .expect("live event");
    assert!(matches!(
        event,
        RoutedEvent::Live { attempt, update, .. }
            if attempt == "attempt-1"
                && update
                    == whalerein_hub::LiveUpdate::Delta {
                        block_id: "reasoning-0".into(),
                        kind: whalerein_hub::LiveBlockKind::Reasoning,
                        text: "think".into(),
                    }
    ));
}

#[tokio::test]
async fn a_pending_send_reply_is_pending_then_committed_after_the_source_settles() {
    let gate = Gate::new();
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))
    .with_execute_gate(gate.clone())])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let phone = device(PHONE);
    let session = session_id(
        &fixture
            .hub
            .sessions(&phone, &instance.public_id)
            .expect("sessions"),
    );
    let hub = fixture.hub.clone();
    let sender = {
        let hub = hub.clone();
        let phone = phone.clone();
        let session = session.clone();
        tokio::spawn(async move {
            hub.dispatch(&phone, send_op(&session, "hello", "op-send-pending"))
                .await
        })
    };
    tokio::time::timeout(Duration::from_secs(2), gate.wait_entered())
        .await
        .expect("send reached the source");

    let reply_op = |id: &str| {
        op(
            id,
            OperationTarget::Session(session.clone()),
            OperationKind::ReadMessageReply,
            OperationPayload::MessageReply {
                submitted: "op-send-pending".into(),
            },
        )
    };
    let pending = hub
        .dispatch(&phone, reply_op("op-reply-pending"))
        .await
        .expect("pending reply");
    assert_eq!(
        pending
            .result
            .as_ref()
            .and_then(|value| value.get("state"))
            .and_then(|value| value.as_str()),
        Some("pending")
    );

    gate.release();
    sender.await.expect("send task").expect("send");
    let committed = hub
        .dispatch(&phone, reply_op("op-reply-committed"))
        .await
        .expect("committed reply");
    assert_eq!(
        committed
            .result
            .as_ref()
            .and_then(|value| value.get("state"))
            .and_then(|value| value.as_str()),
        Some("committed")
    );
}
