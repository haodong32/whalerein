mod common;

use whalerein_hub::{Rights, ServiceMode, SyntheticInstanceSpec};

use common::*;

fn two_specs() -> Vec<SyntheticInstanceSpec> {
    vec![
        SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
            .with_send()
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Instance B", "fp-b", isolated_store())
            .with_send()
            .with_session(session("native-b", "B", true, true, None)),
    ]
}

#[tokio::test]
async fn ac10_two_authorized_devices_see_one_catalog_and_unchecked_is_excluded() {
    let fixture = fixture(two_specs()).await;
    fixture
        .hub
        .admit_cloud_device(&device("phone-2"), key("phone-2"), Rights::FULL)
        .expect("later sign-in");
    let a = attach(&fixture, "reg-a").await;
    let _b = attach(&fixture, "reg-b").await;
    share(&fixture.hub, &a.public_id).await;

    let first = fixture.hub.catalog(&device(PHONE)).expect("catalog");
    let second = fixture.hub.catalog(&device("phone-2")).expect("catalog");
    assert_eq!(first, second);
    assert_eq!(first.instances.len(), 1);
    assert_eq!(first.instances[0].public_id, a.public_id);
    assert!(first.instances[0].checked);
    assert!(first
        .instances
        .iter()
        .all(|instance| instance.public_id != "reg-b"));

    // The owner still sees the unchecked instance locally, but devices do not.
    assert_eq!(fixture.hub.owner_catalog().expect("owner").len(), 2);
}

#[tokio::test]
async fn ac10_revoked_and_cross_authority_devices_see_nothing() {
    let fixture = fixture(two_specs()).await;
    let a = attach_shared(&fixture, "reg-a").await;
    assert!(fixture
        .hub
        .catalog(&device(PHONE))
        .expect("catalog")
        .instances
        .iter()
        .any(|instance| instance.public_id == a.public_id));

    let grant = fixture
        .hub
        .admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("readmission");
    fixture
        .hub
        .revoke_grant(&grant.grant_id, "owner")
        .expect("revoke");
    assert!(fixture.hub.catalog(&device(PHONE)).is_err());
    assert!(fixture.hub.sessions(&device(PHONE), &a.public_id).is_err());

    fixture
        .hub
        .set_authority(other_authority(), ServiceMode::Cloud)
        .expect("switch");
    assert!(fixture.hub.catalog(&device(PHONE)).is_err());
}

#[tokio::test]
async fn ac10_restricted_grant_still_enforces_operation_rights() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("native-a", "A", true, true, None))])
    .await;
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
    let a = attach_shared(&fixture, "reg-a").await;
    let catalog = fixture.hub.catalog(&device("reader")).expect("catalog");
    assert_eq!(catalog.instances.len(), 1);
    let session = session_id(
        &fixture
            .hub
            .sessions(&device("reader"), &a.public_id)
            .expect("sessions"),
    );
    let denied = fixture
        .hub
        .dispatch(&device("reader"), send_op(&session, "hello", "op-right"))
        .await
        .expect("denied receipt");
    assert_eq!(denied.state, whalerein_hub::ReceiptState::Denied);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac10_catalog_requires_an_active_grant_even_when_a_live_instance_exists() {
    let fixture = fixture(two_specs()).await;
    attach_shared(&fixture, "reg-a").await;
    assert!(fixture.hub.catalog(&device("stranger")).is_err());
    assert_eq!(fixture.hub.owner_catalog().expect("owner").len(), 1);
}
