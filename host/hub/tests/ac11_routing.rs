mod common;

use std::time::Duration;

use whalerein_hub::{ReceiptState, RoutedEvent, SourceEvent, SyntheticInstanceSpec};

use common::*;

fn colliding_specs() -> Vec<SyntheticInstanceSpec> {
    vec![
        SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
            .with_send()
            .with_session(session("shared-native", "Same title", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Instance B", "fp-b", isolated_store())
            .with_send()
            .with_session(session("shared-native", "Same title", true, true, None)),
    ]
}

#[tokio::test]
async fn ac11_colliding_native_ids_get_distinct_public_ids_and_scoped_commands() {
    let fixture = fixture(colliding_specs()).await;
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

    let sent = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session_a, "to A", "op-a"))
        .await
        .expect("send a");
    assert_eq!(sent.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    assert_eq!(fixture.adapter.execute_count("reg-b"), 0);
    assert_eq!(sent.instance.as_deref(), Some(a.public_id.as_str()));

    let interrupted = fixture
        .hub
        .dispatch(&device(PHONE), interrupt_op(&session_b, "op-b"))
        .await
        .expect("interrupt b");
    assert_eq!(interrupted.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    assert_eq!(fixture.adapter.execute_count("reg-b"), 1);
}

#[tokio::test]
async fn ac11_two_local_frontends_attaching_one_runtime_create_one_instance() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_session(session("native-1", "One", true, true, None))])
    .await;
    let first = attach(&fixture, "reg-a").await;
    let mut second_candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    second_candidate.registration_key = "frontend-b".to_string();
    second_candidate.label = "Frontend B".to_string();
    let second = fixture
        .hub
        .attach_candidate(PRODUCT, &second_candidate)
        .await
        .expect("second frontend");
    assert_eq!(first.public_id, second.public_id);
    assert_eq!(fixture.hub.owner_catalog().expect("owner").len(), 1);
}

#[tokio::test]
async fn ac11_watches_and_cache_rows_stay_scoped_to_one_instance() {
    let fixture = fixture(colliding_specs()).await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session_a).await;
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("shared-native".into()),
            from: None,
            messages: history_messages(1),
            cursor: whalerein_hub::HistoryCursor("a".into()),
        },
    );
    fixture.adapter.emit(
        "reg-b",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("shared-native".into()),
            from: None,
            messages: history_messages(2),
            cursor: whalerein_hub::HistoryCursor("b".into()),
        },
    );
    match next_event(&mut events, Duration::from_secs(2)).await {
        Some(RoutedEvent::HistoryBatch {
            session, messages, ..
        }) => {
            assert_eq!(session, session_a);
            assert_eq!(messages.len(), 1);
        }
        other => panic!("expected scoped history, got {other:?}"),
    }
    // No second queued event from instance B.
    assert!(next_event(&mut events, Duration::from_millis(100))
        .await
        .is_none());
    let sessions_b = fixture
        .hub
        .sessions(&device(PHONE), &b.public_id)
        .expect("b");
    assert_eq!(sessions_b.sessions.len(), 1);
    assert_ne!(sessions_b.sessions[0].session_id, session_a);
}
