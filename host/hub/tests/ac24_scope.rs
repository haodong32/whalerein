mod common;

use whalerein_hub::{ReceiptState, SyntheticInstanceSpec};

use common::*;

fn shared_spec() -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", shared_store("store-1"))
        .with_send()
        .with_session(session("native-1", "Shared", true, true, Some("store-1")))
}

#[tokio::test]
async fn ac24_unproved_known_id_is_denied_on_read_watch_and_fork() {
    let fixture = fixture(vec![shared_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let proved = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), read_op(&proved, "op-proved"))
            .await
            .expect("read")
            .state,
        ReceiptState::Confirmed
    );

    fixture.adapter.set_inventory(
        "reg-a",
        vec![session("native-1", "Shared", false, false, Some("store-1"))],
    );
    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());

    let known = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&proved, "op-known-read"))
        .await
        .expect("denied");
    assert_eq!(known.state, ReceiptState::Denied);
    assert!(fixture.hub.watch(&device(PHONE), &proved).await.is_err());
    let fork = fixture
        .hub
        .dispatch(&device(PHONE), fork_op(&proved, "op-known-fork"))
        .await
        .expect("denied");
    assert_eq!(fork.state, ReceiptState::Denied);
    // Reads use the passive history path, not the mutation execute path.
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac24_explicit_store_opt_in_exposes_reads_but_not_mutations() {
    let fixture = fixture(vec![shared_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture.adapter.set_inventory(
        "reg-a",
        vec![session("native-1", "Shared", false, false, Some("store-1"))],
    );
    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());

    fixture
        .hub
        .set_store_consent("store-1", true)
        .expect("opt in");
    let visible = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    assert_eq!(visible.sessions.len(), 1);
    let session = visible.sessions[0].session_id.clone();
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), read_op(&session, "op-consented-read"))
            .await
            .expect("read")
            .state,
        ReceiptState::Confirmed
    );
    let send = fixture
        .hub
        .dispatch(
            &device(PHONE),
            send_op(&session, "hello", "op-consented-send"),
        )
        .await
        .expect("denied");
    assert_eq!(send.state, ReceiptState::Denied);
    // Reads use the passive history path, not the mutation execute path.
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac24_restart_does_not_widen_an_unproved_shared_scope() {
    let fixture = fixture(vec![shared_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture.adapter.set_inventory(
        "reg-a",
        vec![session("native-1", "Shared", false, false, Some("store-1"))],
    );
    fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());

    fixture.hub.close();
    drop(fixture.hub);
    let hub = whalerein_hub::Hub::open(whalerein_hub::HubConfig::new(fixture.dir.path()))
        .expect("reopen");
    hub.register_adapter(fixture.adapter.clone())
        .expect("adapter");
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let reattached = hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("reattach");
    hub.refresh_inventory(&reattached.public_id)
        .await
        .expect("refresh");
    assert!(hub
        .sessions(&device(PHONE), &reattached.public_id)
        .expect("sessions")
        .sessions
        .is_empty());
}

#[tokio::test]
async fn ac24_an_unproved_session_in_another_instance_stays_hidden() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "Proved", "fp-a", shared_store("store-1"))
            .with_send()
            .with_session(session("native-1", "Proved", true, true, Some("store-1"))),
        SyntheticInstanceSpec::new("reg-b", "Unproved", "fp-b", shared_store("store-1"))
            .with_send()
            .with_session(session(
                "native-1",
                "Unproved",
                false,
                false,
                Some("store-1"),
            )),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    assert_eq!(
        fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a")
            .sessions
            .len(),
        1
    );
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &b.public_id)
        .expect("b")
        .sessions
        .is_empty());

    let session_a = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("a"),
    );
    fixture
        .hub
        .set_checked(&a.public_id, false)
        .expect("uncheck a");
    let denied = fixture
        .hub
        .dispatch(&device(PHONE), read_op(&session_a, "op-other-instance"))
        .await
        .expect("denied");
    assert_eq!(denied.state, ReceiptState::Denied);
}

#[tokio::test]
async fn ac24_store_consent_is_authority_scoped() {
    let fixture = fixture(vec![shared_spec()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture
        .hub
        .set_store_consent("store-1", true)
        .expect("consent");
    let _ = instance;
    fixture
        .hub
        .set_authority(other_authority(), whalerein_hub::ServiceMode::Cloud)
        .expect("switch");
    fixture
        .hub
        .set_authority(cloud_authority(), whalerein_hub::ServiceMode::Cloud)
        .expect("return");
    // Consent is restored for its own authority.
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture.adapter.set_inventory(
        "reg-a",
        vec![session("native-1", "Shared", false, false, Some("store-1"))],
    );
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
