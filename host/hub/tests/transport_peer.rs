//! Transport peer keys are bound to the active grant and removed on revoke.

use whalerein_hub::{AuthorityId, DeviceId, Hub, HubConfig, PublicKeyRef, Rights, ServiceMode};

#[tokio::test]
async fn peer_key_follows_the_active_grant() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let device = DeviceId::parse("phone").unwrap();
    let public = [7u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN];
    let grant = hub
        .admit_cloud_device(
            &device,
            PublicKeyRef::from_public_key(&public),
            Rights::FULL,
        )
        .unwrap();
    assert!(hub.transport_peer(&device).unwrap().is_none());
    hub.register_transport_peer(&device, &public, &grant.grant_id)
        .unwrap();
    let (stored, grant_id) = hub.transport_peer(&device).unwrap().unwrap();
    assert_eq!(stored, public);
    assert_eq!(grant_id, grant.grant_id);

    // A different key cannot be attached to this grant.
    assert!(hub
        .register_transport_peer(
            &device,
            &[8u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
            &grant.grant_id
        )
        .is_err());

    assert!(hub.revoke_grant(&grant.grant_id, "owner").unwrap());
    assert!(hub.transport_peer(&device).unwrap().is_none());

    // Re-pairing the same key reuses the grant; a different key requires
    // recovery instead of silently replacing the identity.
    let paired = hub.admit_paired_device(&device, &public).unwrap();
    let again = hub.admit_paired_device(&device, &public).unwrap();
    assert_eq!(paired.grant_id, again.grant_id);
    assert!(hub
        .admit_paired_device(&device, &[9u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN])
        .is_err());
}
