mod common;

use whalerein_hub::{Availability, CatalogSelection, Rights, ServiceMode, SyntheticInstanceSpec};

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

#[tokio::test]
async fn ac10_conflict_to_offline_advances_catalog_generation() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("run-a", "Web", "endpoint-a", isolated_store()),
        SyntheticInstanceSpec::new("run-b", "Web", "endpoint-b", isolated_store()),
    ])
    .await;
    fixture.adapter.set_incarnation("run-b", "inc-2");
    let first = attach_shared(&fixture, "run-a").await;
    let mut sibling = fixture.adapter.candidate("run-b").expect("sibling");
    sibling.agent_key = fixture
        .adapter
        .candidate("run-a")
        .expect("candidate")
        .agent_key;
    let conflict = fixture
        .hub
        .attach_candidate(PRODUCT, &sibling)
        .await
        .expect("conflicting attach");
    assert_eq!(conflict.public_id, first.public_id);

    // A delayed response from this Conflict catalog must not overwrite the
    // Offline catalog that follows when both incarnations disappear.
    let delayed_conflict = fixture
        .hub
        .catalog(&device(PHONE))
        .expect("conflict catalog");
    assert_eq!(delayed_conflict.instances.len(), 1);
    assert_eq!(
        delayed_conflict.instances[0].availability,
        Availability::Conflict
    );
    assert!(delayed_conflict.instances[0].conflict);
    assert_eq!(delayed_conflict.selection, CatalogSelection::Unavailable);

    fixture.adapter.set_incarnation("run-a", "closed");
    fixture.adapter.set_incarnation("run-b", "closed");
    fixture
        .hub
        .resolve_agent_conflict(&first.public_id)
        .await
        .expect("resolve conflict");
    let fresh_offline = fixture
        .hub
        .catalog(&device(PHONE))
        .expect("offline catalog");
    assert_eq!(fresh_offline.instances.len(), 1);
    assert_eq!(
        fresh_offline.instances[0].availability,
        Availability::Offline
    );
    assert!(!fresh_offline.instances[0].conflict);
    assert!(fresh_offline.instances[0].checked);
    assert!(
        fresh_offline.visibility_generation > delayed_conflict.visibility_generation,
        "generation did not advance: delayed Conflict@{} catalog could overwrite fresh Offline@{} catalog",
        delayed_conflict.visibility_generation,
        fresh_offline.visibility_generation
    );
}

#[tokio::test]
async fn ac10_stale_to_online_reregistration_advances_catalog_generation() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_session(session("native-a", "A", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::Partial);
    let refresh = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("partial refresh");
    assert_eq!(refresh.reason, "partial");
    let delayed_stale = fixture.hub.catalog(&device(PHONE)).expect("stale catalog");
    assert_eq!(delayed_stale.instances.len(), 1);
    assert_eq!(delayed_stale.instances[0].availability, Availability::Stale);
    assert_eq!(
        delayed_stale.instances[0].current_instance_id.as_deref(),
        Some("inc-1")
    );

    // Re-registering the same live incarnation restores Online without an
    // incarnation change.
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let restored = fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("same-incarnation re-registration");
    assert_eq!(restored.public_id, instance.public_id);
    assert_eq!(restored.availability, Availability::Online);
    assert_eq!(restored.incarnation, "inc-1");
    let fresh_online = fixture.hub.catalog(&device(PHONE)).expect("online catalog");
    assert_eq!(fresh_online.instances.len(), 1);
    assert_eq!(fresh_online.instances[0].availability, Availability::Online);
    assert!(
        fresh_online.visibility_generation > delayed_stale.visibility_generation,
        "generation did not advance: delayed Stale@{} catalog could overwrite fresh Online@{} catalog",
        delayed_stale.visibility_generation,
        fresh_online.visibility_generation
    );
}
