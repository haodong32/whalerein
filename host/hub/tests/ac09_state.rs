mod common;

use std::fs;

use whalerein_hub::{Hub, HubConfig, HubError, ServiceMode};

use common::*;

#[tokio::test]
async fn ac09_fresh_authority_leaves_unrelated_installations_untouched() {
    let dir = tempfile::tempdir().expect("temp dir");
    let legacy = dir.path().join("legacy-grants.json");
    fs::write(&legacy, b"{\"legacy\":true}").expect("legacy file");
    let agent_data = dir.path().join("agent-data");
    fs::create_dir_all(&agent_data).expect("agent data");
    let transcript = agent_data.join("history.txt");
    fs::write(&transcript, b"agent-owned transcript").expect("transcript");

    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    assert!(hub.authority().is_none());
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("set cloud");
    assert!(hub.owner_catalog().expect("owner catalog").is_empty());
    assert!(hub.catalog(&device(PHONE)).is_err());
    drop(hub);

    assert_eq!(fs::read(&legacy).expect("legacy"), b"{\"legacy\":true}");
    assert_eq!(
        fs::read(&transcript).expect("transcript"),
        b"agent-owned transcript"
    );
    assert!(legacy.exists());
}

#[tokio::test]
async fn ac09_single_current_writer_is_refused_and_released_on_close() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("first hub");
    assert!(matches!(
        Hub::open(HubConfig::new(dir.path())),
        Err(HubError::StateLocked)
    ));
    hub.close();
    drop(hub);
    let reopened = Hub::open(HubConfig::new(dir.path())).expect("after close");
    drop(reopened);
}

#[tokio::test]
async fn ac09_restart_recovers_its_own_current_format_journal_and_identity() {
    let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-1", "One", true, true, None));
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "hello", "op-restart"))
        .await
        .expect("dispatch");
    fixture.hub.close();
    drop(fixture.hub);

    let hub = Hub::open(HubConfig::new(fixture.dir.path())).expect("reopen");
    assert_eq!(
        hub.authority().expect("authority").authority,
        cloud_authority()
    );
    let recovered = hub
        .recover(&device(PHONE), "op-restart")
        .expect("recover")
        .expect("journal");
    assert_eq!(recovered.state, whalerein_hub::ReceiptState::Confirmed);
    assert!(hub.resume_grant(&device(PHONE), key(PHONE)).is_ok());
    let catalog = hub.owner_catalog().expect("owner catalog");
    assert_eq!(catalog.len(), 1);
    assert!(catalog[0].checked);

    hub.register_adapter(fixture.adapter.clone())
        .expect("adapter");
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let reattached = hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("reattach");
    assert_eq!(reattached.public_id, instance.public_id);
    assert!(reattached.checked);
}
