mod common;

use std::time::Duration;

use whalerein_hub::{AgentAdapter, ReceiptState, RoutedEvent, SourceEvent, SyntheticInstanceSpec};

use common::*;

#[tokio::test]
async fn ac23_third_adapter_registers_discovers_and_routes_two_instances() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "Synthetic A", "fp-a", isolated_store())
            .with_send()
            .with_session(session("same-native", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Synthetic B", "fp-b", isolated_store())
            .with_send()
            .with_session(session("same-native", "B", true, true, None)),
    ])
    .await;
    let discovered = fixture.hub.discover().await.expect("discover");
    assert_eq!(discovered.len(), 2);
    assert!(discovered
        .iter()
        .all(|source| source.product_key == "synthetic"));
    assert!(discovered
        .iter()
        .all(|source| source.candidate.install == whalerein_hub::InstallState::Installed));

    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &b.public_id)
            .expect("b"),
    );
    assert_ne!(session_a, session_b);
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), send_op(&session_a, "a", "op-a"))
            .await
            .expect("a")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), send_op(&session_b, "b", "op-b"))
            .await
            .expect("b")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    assert_eq!(fixture.adapter.execute_count("reg-b"), 1);
}

#[tokio::test]
async fn ac23_asymmetric_capabilities_reject_unsupported_send_before_native_call() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "Observation", "fp-a", isolated_store())
            .observation_only()
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Sender", "fp-b", isolated_store())
            .with_send()
            .with_session(session("native-b", "B", true, true, None)),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let session_b = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &b.public_id)
            .expect("b"),
    );
    let rejected = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session_a, "no", "op-obs"))
        .await
        .expect("rejected");
    assert_eq!(rejected.state, ReceiptState::Rejected);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), send_op(&session_b, "yes", "op-send"))
            .await
            .expect("sent")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(fixture.adapter.execute_count("reg-b"), 1);
}

#[tokio::test]
async fn ac23_stale_handle_after_reincarnation_is_rejected_until_inventory_refresh() {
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

    fixture.adapter.set_incarnation("reg-a", "inc-2");
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let reattached = fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("reattach");
    assert_eq!(reattached.public_id, instance.public_id);
    assert_eq!(reattached.incarnation, "inc-2");

    let stale = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-stale"))
        .await
        .expect("denied");
    assert_eq!(stale.state, ReceiptState::Denied);

    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    let refreshed_session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), read_op(&refreshed_session, "op-refreshed"))
            .await
            .expect("read")
            .state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn ac23_disconnect_after_admission_preserves_unknown_without_replay() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))
    .disconnect_after_admit()])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let first = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-lost"))
        .await
        .expect("unknown");
    assert_eq!(first.state, ReceiptState::Unknown);
    let second = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-lost"))
        .await
        .expect("duplicate");
    assert_eq!(second.state, ReceiptState::Unknown);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    assert_eq!(
        fixture
            .hub
            .recover(&device(PHONE), "op-lost")
            .expect("recover")
            .expect("row")
            .state,
        ReceiptState::Unknown
    );
}

#[tokio::test]
async fn ac23_adapter_is_registered_once_and_only_by_product_key() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_session(session("native-a", "A", true, true, None))])
    .await;
    assert!(fixture.adapter.product_key() == "synthetic");
    assert!(fixture
        .hub
        .register_adapter(fixture.adapter.clone())
        .is_err());
    // A watch only carries committed typed events, never product branches.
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
        SourceEvent::QueueChanged {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            entries: Vec::new(),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(1)).await,
        Some(RoutedEvent::QueueChanged { .. })
    ));
}
