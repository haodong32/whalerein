mod common;

use std::time::Duration;

use whalerein_hub::{
    AuthorityId, DeviceId, Hub, HubConfig, HubError, PairingInvitation, Rights, ServiceMode,
};

use common::*;

#[tokio::test]
async fn ac07_fresh_cloud_device_receives_a_grant_and_restart_resumes_the_same_identity() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    assert!(hub.authority().is_none());
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("set cloud");
    let grant = hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("fresh cloud admission requires no pairing");
    assert!(!grant.revoked);
    assert_eq!(grant.mode, ServiceMode::Cloud);
    assert!(hub
        .catalog(&device(PHONE))
        .expect("catalog")
        .instances
        .is_empty());
    let grant_id = grant.grant_id.clone();
    hub.close();
    drop(hub);

    let reopened = Hub::open(HubConfig::new(dir.path())).expect("reopen");
    let binding = reopened.authority().expect("authority resumed");
    assert_eq!(binding.authority, cloud_authority());
    assert_eq!(binding.mode, ServiceMode::Cloud);
    let resumed = reopened
        .resume_grant(&device(PHONE), key(PHONE))
        .expect("resume with the same key");
    assert_eq!(resumed.grant_id, grant_id);
    assert!(matches!(
        reopened.resume_grant(&device(PHONE), key("missing-key")),
        Err(HubError::RecoveryRequired)
    ));
}

#[tokio::test]
async fn ac07_standalone_requires_an_explicit_pairing_invitation() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    hub.set_authority(standalone_authority(), ServiceMode::Standalone)
        .expect("set standalone");
    assert!(matches!(
        hub.admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL),
        Err(HubError::PairingRequired)
    ));
    assert!(matches!(
        hub.catalog(&device(PHONE)),
        Err(HubError::Unauthorized)
    ));
    let invitation: PairingInvitation = hub
        .create_pairing_invitation(Rights::FULL, Duration::from_secs(60))
        .expect("invitation");
    assert!(matches!(
        hub.redeem_pairing_invitation(
            &invitation.invitation_id,
            "wrong-secret",
            &device(PHONE),
            key(PHONE)
        ),
        Err(HubError::InvitationInvalid)
    ));
    let grant = hub
        .redeem_pairing_invitation(
            &invitation.invitation_id,
            invitation.secret(),
            &device(PHONE),
            key(PHONE),
        )
        .expect("redeem invitation");
    assert_eq!(grant.mode, ServiceMode::Standalone);
    assert!(hub.catalog(&device(PHONE)).is_ok());
    assert!(matches!(
        hub.redeem_pairing_invitation(
            &invitation.invitation_id,
            invitation.secret(),
            &device("other"),
            key("other")
        ),
        Err(HubError::InvitationInvalid)
    ));
}

#[tokio::test]
async fn ac07_a_different_workspace_denies_the_stored_grant_and_returning_restores_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("set cloud");
    hub.admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("admit");
    hub.set_authority(other_authority(), ServiceMode::Cloud)
        .expect("switch workspace");
    assert!(matches!(
        hub.resume_grant(&device(PHONE), key(PHONE)),
        Err(HubError::Unauthorized)
    ));
    assert!(matches!(
        hub.catalog(&device(PHONE)),
        Err(HubError::Unauthorized)
    ));
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("switch back");
    assert!(hub.resume_grant(&device(PHONE), key(PHONE)).is_ok());
}

#[tokio::test]
async fn ac07_revoked_device_is_denied_and_signing_in_again_does_not_restore_it() {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open(HubConfig::new(dir.path())).expect("open");
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("set cloud");
    let grant = hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("admit");
    assert!(hub.revoke_grant(&grant.grant_id, "owner").expect("revoke"));
    assert!(matches!(
        hub.catalog(&device(PHONE)),
        Err(HubError::Revoked)
    ));
    assert!(matches!(
        hub.resume_grant(&device(PHONE), key(PHONE)),
        Err(HubError::Revoked)
    ));
    assert!(matches!(
        hub.admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL),
        Err(HubError::Revoked)
    ));
}

#[tokio::test]
async fn ac07_authority_switch_does_not_carry_the_checked_set() {
    let spec =
        whalerein_hub::SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    assert!(fixture
        .hub
        .owner_catalog()
        .expect("owner catalog")
        .iter()
        .any(|row| row.public_id == instance.public_id && row.checked));

    fixture
        .hub
        .set_authority(standalone_authority(), ServiceMode::Standalone)
        .expect("switch standalone");
    assert!(fixture
        .hub
        .owner_catalog()
        .expect("owner catalog")
        .is_empty());
    let invitation = fixture
        .hub
        .create_pairing_invitation(Rights::FULL, Duration::from_secs(60))
        .expect("invitation");
    fixture
        .hub
        .redeem_pairing_invitation(
            &invitation.invitation_id,
            invitation.secret(),
            &device(PHONE),
            key(PHONE),
        )
        .expect("pair");
    assert!(fixture
        .hub
        .catalog(&device(PHONE))
        .expect("catalog")
        .instances
        .is_empty());

    fixture
        .hub
        .set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("switch back");
    let restored = fixture.hub.owner_catalog().expect("owner catalog");
    assert_eq!(restored.len(), 1);
    assert!(restored[0].checked);
    assert_eq!(restored[0].public_id, instance.public_id);
}

#[tokio::test]
async fn ac07_a_device_without_a_grant_gets_no_catalog_or_sessions() {
    let spec =
        whalerein_hub::SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store());
    let fixture = fixture(vec![spec]).await;
    attach_shared(&fixture, "reg-a").await;
    let unknown = DeviceId::parse("unpaired").expect("device");
    assert!(matches!(
        fixture.hub.catalog(&unknown),
        Err(HubError::Unauthorized)
    ));
    assert!(matches!(
        fixture.hub.sessions(&unknown, "unknown-instance"),
        Err(HubError::Unauthorized)
    ));
    let _ = AuthorityId::cloud("acct", "ws");
}
