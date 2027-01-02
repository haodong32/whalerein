mod common;

use std::sync::Arc;
use std::time::Duration;

use whalerein_hub::{
    DeviceId, Hub, HubConfig, HubError, JournalState, OperationKind, OperationPayload,
    OperationTarget, ReceiptState, Rights, RoutedEvent, SourceEvent,
};

use common::*;

fn send_instance() -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
}

#[tokio::test]
async fn ac08_durable_admission_precedes_native_call_and_duplicates_do_not_reinvoke() {
    let fixture = fixture(vec![send_instance()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let list = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    let session = session_id(&list);

    let first = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-1"))
        .await
        .expect("dispatch");
    assert_eq!(first.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);

    let duplicate = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-1"))
        .await
        .expect("duplicate");
    assert_eq!(duplicate.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);

    let changed = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "changed", "op-1"))
        .await;
    assert!(matches!(changed, Err(HubError::OperationConflict(_))));
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);

    let recovered = fixture
        .hub
        .recover(&device(PHONE), "op-1")
        .expect("recover")
        .expect("recorded");
    assert_eq!(recovered.state, ReceiptState::Confirmed);
}

#[tokio::test]
async fn ac08_transport_loss_after_admission_is_unknown_and_never_retried() {
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .disconnect_after_admit();
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let first = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-loss"))
        .await
        .expect("dispatch");
    assert_eq!(first.state, ReceiptState::Unknown);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);

    let retried = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-loss"))
        .await
        .expect("duplicate");
    assert_eq!(retried.state, ReceiptState::Unknown);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    let recovered = fixture
        .hub
        .recover(&device(PHONE), "op-loss")
        .expect("recover")
        .expect("recorded");
    assert_eq!(recovered.state, ReceiptState::Unknown);
}

#[tokio::test]
async fn ac08_crash_between_admission_and_receipt_recovers_unknown_without_second_call() {
    let gate = Gate::new();
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_execute_gate(gate.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let hub = fixture.hub.clone();
    let operation = send_op(&session, "hello", "op-crash");
    let task = tokio::spawn(async move { hub.dispatch(&device(PHONE), operation).await });
    gate.wait_entered().await;
    task.abort();
    let _ = task.await;

    let recovered = fixture
        .hub
        .recover(&device(PHONE), "op-crash")
        .expect("recover before restart")
        .expect("admitted row");
    assert_eq!(recovered.state, ReceiptState::Admitted);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);

    fixture.hub.close();
    drop(fixture.hub);
    let reopened = Hub::open(HubConfig::new(fixture.dir.path())).expect("reopen");
    let recovered_again = reopened
        .recover(&device(PHONE), "op-crash")
        .expect("recover after restart")
        .expect("durable row");
    assert_eq!(recovered_again.state, ReceiptState::Unknown);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

/// A real process restart cannot call `Hub::recover` first. The admitted row
/// itself must be reconciled to `unknown` when the next Hub opens the store,
/// otherwise a retried command is reported as still in progress forever.
#[tokio::test]
async fn ac08_restart_reconciles_an_admitted_command_without_an_explicit_recover() {
    let gate = Gate::new();
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_execute_gate(gate.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let hub = fixture.hub.clone();
    let operation = send_op(&session, "hello", "op-restart-admitted");
    let task = tokio::spawn(async move { hub.dispatch(&device(PHONE), operation).await });
    gate.wait_entered().await;
    task.abort();
    let _ = task.await;

    // Simulate the Hub process disappearing without any recovery call.
    fixture.hub.close();
    let Fixture { dir, hub, adapter } = fixture;
    drop(hub);
    drop(adapter);

    let reopened = Hub::open(HubConfig::new(dir.path())).expect("reopen");
    let row = reopened
        .command_result(&device(PHONE), "op-restart-admitted")
        .expect("command result")
        .expect("durable row");
    assert_eq!(
        row.state,
        JournalState::Unknown,
        "opening the store after a restart must reconcile an admitted row to unknown"
    );
    let duplicate = reopened
        .dispatch(
            &device(PHONE),
            send_op(&session, "hello", "op-restart-admitted"),
        )
        .await
        .expect("duplicate");
    assert_eq!(
        duplicate.state,
        ReceiptState::Unknown,
        "a duplicate after a restart must report unknown, not still in progress"
    );
}

#[tokio::test]
async fn ac08_recover_does_not_mutate_in_flight_admitted_operation() {
    let gate = Gate::new();
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_execute_gate(gate.clone());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );

    let hub = fixture.hub.clone();
    let operation = send_op(&session, "hello", "op-in-flight");
    let task = tokio::spawn(async move { hub.dispatch(&device(PHONE), operation).await });
    gate.wait_entered().await;

    // While the native send is still in flight, recovering must observe
    // Admitted without mutating the durable journal row to Unknown.
    let recovered = fixture
        .hub
        .recover(&device(PHONE), "op-in-flight")
        .expect("recover while in flight")
        .expect("admitted row");
    assert_eq!(
        recovered.state,
        ReceiptState::Admitted,
        "Hub::recover must not turn a live in-flight operation into Unknown"
    );
    let stored = fixture
        .hub
        .command_result(&device(PHONE), "op-in-flight")
        .expect("command result")
        .expect("durable row");
    assert_eq!(
        stored.state,
        JournalState::Admitted,
        "Store::recover_journal must not mutate an in-flight admitted row in SQLite"
    );
    assert_eq!(stored.detail, None);

    // Releasing the gate lets the live operation finish cleanly as Confirmed.
    gate.release();
    let finished = task.await.expect("task joined").expect("dispatch");
    assert_eq!(finished.state, ReceiptState::Confirmed);
    let after = fixture
        .hub
        .recover(&device(PHONE), "op-in-flight")
        .expect("recover after finish")
        .expect("confirmed row");
    assert_eq!(after.state, ReceiptState::Confirmed);
}

#[tokio::test]
async fn ac08_history_gap_is_repaired_from_committed_history() {
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_history(history_messages(3));
    let fixture = fixture(vec![spec]).await;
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
        SourceEvent::Gap {
            scope: instance.public_id.clone(),
            reason: "test".into(),
        },
    );
    match next_event(&mut events, Duration::from_secs(2)).await {
        Some(RoutedEvent::Gap {
            instance: scoped, ..
        }) => {
            assert_eq!(scoped, instance.public_id);
        }
        other => panic!("expected scoped gap, got {other:?}"),
    }
    let history = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session, "op-history"))
        .await
        .expect("read history");
    assert_eq!(history.state, ReceiptState::Confirmed);
    let messages = history
        .result
        .as_ref()
        .and_then(|value| value.get("messages"))
        .and_then(|value| value.as_array())
        .expect("history messages");
    assert_eq!(messages.len(), 3);
}

#[tokio::test]
async fn ac08_recovery_is_scoped_to_the_original_device_and_grant() {
    let fixture = fixture(vec![send_instance()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-scope"))
        .await
        .expect("dispatch");
    fixture
        .hub
        .admit_cloud_device(&device("other-phone"), key("other"), Rights::FULL)
        .expect("second device");
    assert!(fixture
        .hub
        .recover(&device("other-phone"), "op-scope")
        .expect("recover")
        .is_none());
    assert!(fixture
        .hub
        .recover(&DeviceId::parse("stranger").expect("device"), "op-scope")
        .expect("recover")
        .is_none());
}

#[tokio::test]
async fn ac08_service_status_and_owner_projection_are_local_only() {
    let fixture = fixture(vec![send_instance()]).await;
    let _instance = attach_shared(&fixture, "reg-a").await;
    let status = fixture.hub.service_status();
    assert_eq!(status.mode, Some(whalerein_hub::ServiceMode::Cloud));
    assert!(status.enrolled);
    assert_eq!(
        status.protocol_version,
        whalerein_hub::CURRENT_PROTOCOL_VERSION
    );
    let owner = fixture.hub.owner_catalog().expect("owner catalog");
    assert_eq!(owner.len(), 1);
    assert!(matches!(
        fixture.hub.catalog(&device("unpaired")),
        Err(HubError::Unauthorized)
    ));
    // Avoid an unused import warning for source-level helpers.
    let _ = (
        OperationKind::Send,
        OperationPayload::None,
        OperationTarget::Instance("x".into()),
        Arc::strong_count(&fixture.adapter),
    );
}
