mod common;

use std::time::Duration;

use whalerein_hub::{
    Decision, IsolationConfig, ReceiptState, RoutedEvent, SourceEvent, SyntheticInstanceSpec,
};

use common::*;

fn worker(registration: &str, fingerprint: &str, native: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_send()
        .with_session(session(native, "Session", true, true, None))
}

#[tokio::test]
async fn ac28_stalled_read_on_a_does_not_delay_approval_or_interrupt_on_b() {
    let read_gate = Gate::new();
    let fixture = fixture(vec![
        worker("reg-a", "fp-a", "native-a").with_read_gate(read_gate.clone()),
        worker("reg-b", "fp-b", "native-b").with_approval(approval_fixture(
            "approval-b",
            "native-b",
            "guard-b",
        )),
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

    let hub = fixture.hub.clone();
    let stalled_session = session_a.clone();
    let stalled = tokio::spawn(async move {
        hub.dispatch(&device(PHONE), read_op(&stalled_session, "op-stalled-read"))
            .await
    });
    read_gate.wait_entered().await;

    let mut events = watch_session(&fixture.hub, &device(PHONE), &session_b).await;
    fixture.adapter.emit(
        "reg-b",
        SourceEvent::ApprovalRequested(approval_fixture("approval-b", "native-b", "guard-b")),
    );
    let approval = next_approval(&mut events).await;
    let digest = approval_digest(&approval);
    let mut approve = approval_op(&approval, Decision::Approve, &digest, 1, "op-approve-b");
    approve.deadline_ms = 1_000;
    let approved = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.hub.dispatch(&device(PHONE), approve),
    )
    .await
    .expect("approval deadline")
    .expect("approved");
    assert_eq!(approved.state, ReceiptState::Confirmed);

    let mut interrupt = interrupt_op(&session_b, "op-interrupt-b");
    interrupt.deadline_ms = 1_000;
    let interrupted = tokio::time::timeout(
        Duration::from_secs(2),
        fixture.hub.dispatch(&device(PHONE), interrupt),
    )
    .await
    .expect("interrupt deadline")
    .expect("interrupted");
    assert_eq!(interrupted.state, ReceiptState::Confirmed);

    read_gate.release();
    let read = stalled.await.expect("join").expect("read");
    assert_eq!(read.state, ReceiptState::Confirmed);
}

#[tokio::test]
async fn ac28_saturated_preview_produces_a_scoped_gap_without_mutation_replay() {
    let limits = IsolationConfig {
        event_buffer: 4,
        ..IsolationConfig::default()
    };
    let fixture = fixture_with(
        vec![
            worker("reg-a", "fp-a", "native-a"),
            worker("reg-b", "fp-b", "native-b"),
        ],
        limits,
    )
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
    let mut events_a = watch_session(&fixture.hub, &device(PHONE), &session_a).await;
    let mut events_b = watch_session(&fixture.hub, &device(PHONE), &session_b).await;

    for index in 0..50 {
        fixture.adapter.emit(
            "reg-a",
            SourceEvent::HistoryBatch {
                session: whalerein_hub::NativeSessionId("native-a".into()),
                from: None,
                messages: history_messages(1),
                cursor: whalerein_hub::HistoryCursor(format!("cursor-{index}")),
            },
        );
    }
    fixture.adapter.emit(
        "reg-b",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("native-b".into()),
            from: None,
            messages: history_messages(1),
            cursor: whalerein_hub::HistoryCursor("b-cursor".into()),
        },
    );

    let mut saw_gap = false;
    for _ in 0..64 {
        match next_event(&mut events_a, Duration::from_secs(1)).await {
            Some(RoutedEvent::Gap { instance, .. }) => {
                assert_eq!(instance, a.public_id);
                saw_gap = true;
                break;
            }
            Some(RoutedEvent::HistoryBatch { .. }) => continue,
            Some(other) => panic!("unexpected routed event {other:?}"),
            None => break,
        }
    }
    assert!(saw_gap, "overflow must produce a scoped gap");
    match next_event(&mut events_b, Duration::from_secs(1)).await {
        Some(RoutedEvent::HistoryBatch { .. }) => {}
        other => panic!("healthy instance B lost its event: {other:?}"),
    }
    // No mutation was replayed by the overflow path.
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    assert_eq!(fixture.adapter.execute_count("reg-b"), 0);

    // The client can resynchronize from committed history instead of live
    // output.
    let history = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session_a, "op-resync"))
        .await
        .expect("resync");
    assert_eq!(history.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac28_operation_slots_are_per_instance_and_do_not_block_a_healthy_instance() {
    let limits = IsolationConfig {
        max_operations_per_instance: 1,
        ..IsolationConfig::default()
    };
    let read_gate = Gate::new();
    let fixture = fixture_with(
        vec![
            worker("reg-a", "fp-a", "native-a").with_read_gate(read_gate.clone()),
            worker("reg-b", "fp-b", "native-b"),
        ],
        limits,
    )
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
    let hub = fixture.hub.clone();
    let stalled_session = session_a.clone();
    let stalled = tokio::spawn(async move {
        hub.dispatch(&device(PHONE), read_op(&stalled_session, "op-a-read"))
            .await
    });
    read_gate.wait_entered().await;
    let busy = fixture
        .hub
        .dispatch(&device(PHONE), interrupt_op(&session_a, "op-a-interrupt"))
        .await;
    assert!(matches!(busy, Err(whalerein_hub::HubError::Busy)));
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), interrupt_op(&session_b, "op-b-interrupt"))
            .await
            .expect("b")
            .state,
        ReceiptState::Confirmed
    );
    read_gate.release();
    assert_eq!(
        stalled.await.expect("join").expect("read").state,
        ReceiptState::Confirmed
    );
}
