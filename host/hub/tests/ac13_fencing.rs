mod common;

use std::time::Duration;

use whalerein_hub::{ReceiptState, Rights, RoutedEvent, SourceEvent, SyntheticInstanceSpec};

use common::*;

fn sendable(registration: &str, fingerprint: &str, native: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_send()
        .with_session(session(native, "Session", true, true, None))
}

#[tokio::test]
async fn ac13_uncheck_during_a_watch_stops_publication_and_ignores_late_frames() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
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
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            from: None,
            messages: history_messages(1),
            cursor: whalerein_hub::HistoryCursor("c1".into()),
        },
    );
    assert!(matches!(
        next_event(&mut events, Duration::from_secs(2)).await,
        Some(RoutedEvent::HistoryBatch { .. })
    ));
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            from: None,
            messages: history_messages(3),
            cursor: whalerein_hub::HistoryCursor("c2".into()),
        },
    );
    loop {
        match next_event(&mut events, Duration::from_secs(1)).await {
            Some(RoutedEvent::Gap { .. }) | None => break,
            Some(RoutedEvent::HistoryBatch { .. }) => panic!("late frame was published"),
            Some(_) => {}
        }
    }
}

#[tokio::test]
async fn ac13_uncheck_before_dispatch_denies_without_a_native_call() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    let denied = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-unchecked"))
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac13_confirmed_effect_is_preserved_after_uncheck_without_replay() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-done"))
        .await
        .expect("dispatch");
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    let duplicate = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-done"))
        .await
        .expect("duplicate");
    assert_eq!(duplicate.state, ReceiptState::Confirmed);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
    assert_eq!(
        fixture
            .hub
            .recover(&device(PHONE), "op-done")
            .expect("recover")
            .expect("row")
            .state,
        ReceiptState::Confirmed
    );
}

#[tokio::test]
async fn ac13_unknown_effect_is_preserved_after_uncheck_without_replay() {
    let fixture = fixture(vec![
        sendable("reg-a", "fp-a", "native-a").disconnect_after_admit()
    ])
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
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-unknown"))
        .await
        .expect("dispatch");
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), send_op(&session, "hello", "op-unknown"))
            .await
            .expect("duplicate")
            .state,
        ReceiptState::Unknown
    );
    assert_eq!(fixture.adapter.execute_count("reg-a"), 1);
}

#[tokio::test]
async fn ac13_recheck_advances_the_generation_and_requires_fresh_inventory() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let first_generation = fixture
        .hub
        .owner_catalog()
        .expect("owner")
        .into_iter()
        .find(|row| row.public_id == instance.public_id)
        .expect("row")
        .visibility_generation;
    let unchecked = fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    assert!(unchecked.0 > first_generation);
    let checked = fixture
        .hub
        .set_checked(&instance.public_id, true)
        .expect("recheck");
    assert!(checked.0 > unchecked.0);
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());
    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert_eq!(
        fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions")
            .sessions
            .len(),
        1
    );
}

#[tokio::test]
async fn ac13_revoked_device_loses_watches_and_new_commands() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let grant = fixture
        .hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("grant");
    fixture
        .hub
        .revoke_grant(&grant.grant_id, "owner")
        .expect("revoke");
    assert!(fixture.hub.watch(&device(PHONE), &session).await.is_err());
    let denied = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-revoked"))
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac13_revocation_stops_an_already_open_watch() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    let grant = fixture
        .hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("grant");
    fixture
        .hub
        .revoke_grant(&grant.grant_id, "owner")
        .expect("revoke");
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::HistoryBatch {
            session: whalerein_hub::NativeSessionId("native-a".into()),
            from: None,
            messages: history_messages(2),
            cursor: whalerein_hub::HistoryCursor("revoked".into()),
        },
    );
    loop {
        match next_event(&mut events, Duration::from_secs(1)).await {
            Some(RoutedEvent::Gap { reason, .. }) => {
                assert_eq!(reason, "revoked");
                break;
            }
            Some(RoutedEvent::HistoryBatch { .. }) => panic!("published after revocation"),
            Some(_) => {}
            None => break,
        }
    }
}

#[tokio::test]
async fn ac13_a_distinct_agent_key_registers_a_new_unchecked_agent() {
    let replacement_spec =
        SyntheticInstanceSpec::new("reg-a", "Replacement", "fp-replacement", isolated_store())
            .with_session(session("native-a", "Replaced", true, true, None));
    let fixture = fixture(vec![
        sendable("reg-a", "fp-a", "native-a"),
        replacement_spec.clone(),
    ])
    .await;
    let original = attach_shared(&fixture, "reg-a").await;
    let mut candidate = replacement_spec.candidate();
    // The process reused the adapter registration but presented a distinct
    // durable profile key. Its checked state must stay isolated.
    candidate.agent_key = "replacement-profile".into();
    let registered = fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("replacement attach");
    assert_ne!(registered.public_id, original.public_id);
    assert!(!registered.checked);
    assert!(fixture
        .hub
        .owner_catalog()
        .expect("owner")
        .iter()
        .any(|row| row.public_id == original.public_id && row.checked));
}

#[tokio::test]
async fn ac13_opened_attachment_cannot_serve_after_unshare_or_revocation() {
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
        .expect("public handle")
        .to_string();
    let pulled = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_pull_op(&session, &handle, 0, 16, "op-pull"),
        )
        .await
        .expect("pull");
    assert_eq!(pulled.state, ReceiptState::Confirmed);

    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    let fenced = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_pull_op(&session, &handle, 16, 16, "op-pull-after-unshare"),
        )
        .await
        .expect("fenced");
    assert_eq!(fenced.state, ReceiptState::Denied);

    let grant = fixture
        .hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("grant");
    fixture
        .hub
        .revoke_grant(&grant.grant_id, "owner")
        .expect("revoke");
    let denied = fixture
        .hub
        .dispatch(
            &device(PHONE),
            attachment_pull_op(&session, &handle, 0, 16, "op-pull-after-revoke"),
        )
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 2);
}
