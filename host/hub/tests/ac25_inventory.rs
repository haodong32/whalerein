mod common;

use std::time::Duration;

use whalerein_hub::{Availability, HubError, IsolationConfig, SyntheticInstanceSpec};

use common::*;

fn one(registration: &str, fingerprint: &str, native: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_send()
        .with_session(session(native, "Session", true, true, None))
}

#[tokio::test]
async fn ac25_complete_pages_replace_membership_including_complete_empty() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_send()
    .with_session(session("one", "One", true, true, None))
    .with_session(session("two", "Two", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    assert_eq!(
        fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions")
            .sessions
            .len(),
        2
    );
    fixture.adapter.set_inventory("reg-a", Vec::new());
    let empty = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(empty.replaced_membership);
    assert!(empty.complete);
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());

    fixture
        .adapter
        .set_inventory("reg-a", vec![session("three", "Three", true, true, None)]);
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
async fn ac25_partial_pages_keep_previous_rows_marked_stale() {
    let fixture = fixture(vec![one("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::Partial);
    fixture
        .adapter
        .set_inventory("reg-a", vec![session("other", "Other", true, true, None)]);
    let apply = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(!apply.replaced_membership);
    assert_eq!(apply.reason, "partial");
    let sessions = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    assert_eq!(
        sessions.sessions.len(),
        2,
        "the observed page adds its new row and keeps the unobserved prior row"
    );
    let prior = sessions
        .sessions
        .iter()
        .find(|session| session.title == "Session")
        .expect("the unobserved prior row remains visible");
    assert!(prior.stale, "the unobserved prior row stays stale");
    let observed = sessions
        .sessions
        .iter()
        .find(|session| session.title == "Other")
        .expect("the newly observed row is visible");
    assert!(
        !observed.stale,
        "the row observed on the live partial page is fresh"
    );
}

#[tokio::test]
async fn ac25_inventory_timeout_keeps_stale_rows_without_removing_membership() {
    let limits = IsolationConfig {
        inventory_timeout_ms: 100,
        ..IsolationConfig::default()
    };
    let fixture = fixture_with(vec![one("reg-a", "fp-a", "native-a")], limits).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let gate = Gate::new();
    fixture.adapter.set_list_gate("reg-a", Some(gate.clone()));
    let apply = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(!apply.replaced_membership);
    assert_eq!(apply.reason, "partial");
    let sessions = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    assert_eq!(sessions.sessions.len(), 1);
    assert!(sessions.sessions[0].stale);
}

#[tokio::test]
async fn ac25_offline_instance_keeps_stale_rows_and_leaves_other_instance_complete() {
    let fixture = fixture(vec![
        one("reg-a", "fp-a", "native-a"),
        one("reg-b", "fp-b", "native-b"),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    fixture.hub.mark_offline(&b.public_id).expect("offline");
    let sessions_a = fixture
        .hub
        .sessions(&device(PHONE), &a.public_id)
        .expect("a");
    assert_eq!(sessions_a.sessions.len(), 1);
    assert!(!sessions_a.sessions[0].stale);
    let sessions_b = fixture
        .hub
        .sessions(&device(PHONE), &b.public_id)
        .expect("b");
    assert_eq!(sessions_b.sessions.len(), 1);
    assert!(sessions_b.sessions[0].stale);
    assert_eq!(
        sessions_b.availability,
        whalerein_hub::Availability::Offline
    );

    let catalog = fixture.hub.catalog(&device(PHONE)).expect("catalog");
    let row_a = catalog
        .instances
        .iter()
        .find(|row| row.public_id == a.public_id)
        .expect("a row");
    let row_b = catalog
        .instances
        .iter()
        .find(|row| row.public_id == b.public_id)
        .expect("b row");
    assert!(row_a.connected);
    assert!(!row_b.connected);
    assert_eq!(row_b.availability, whalerein_hub::Availability::Offline);
}

#[tokio::test]
async fn ac25_unshare_during_refresh_cannot_be_undone_by_a_late_page() {
    let fixture = fixture(vec![one("reg-a", "fp-a", "native-a")]).await;
    let instance = attach(&fixture, "reg-a").await;
    fixture
        .hub
        .set_checked(&instance.public_id, true)
        .expect("check");
    let gate = Gate::new();
    fixture.adapter.set_list_gate("reg-a", Some(gate.clone()));

    let hub = fixture.hub.clone();
    let public_id = instance.public_id.clone();
    let refresh = tokio::spawn(async move { hub.refresh_inventory(&public_id).await });
    gate.wait_entered().await;
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    fixture
        .hub
        .set_checked(&instance.public_id, true)
        .expect("recheck");
    gate.release();
    let apply = tokio::time::timeout(Duration::from_secs(2), refresh)
        .await
        .expect("refresh deadline")
        .expect("join")
        .expect("refresh");
    assert!(!apply.replaced_membership);
    assert!(apply.reason == "stale-generation" || apply.reason == "unshared");
    assert!(fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions")
        .sessions
        .is_empty());
}

#[tokio::test]
async fn ac25_unsharing_removes_the_scope_immediately() {
    let fixture = fixture(vec![one("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("uncheck");
    assert!(matches!(
        fixture.hub.sessions(&device(PHONE), &instance.public_id),
        Err(HubError::NotChecked)
    ));
    assert!(fixture
        .hub
        .catalog(&device(PHONE))
        .expect("catalog")
        .instances
        .is_empty());
}

#[tokio::test]
async fn ac25_scoped_result_never_falls_back_to_the_whole_host_cache() {
    let fixture = fixture(vec![
        one("reg-a", "fp-a", "native-a"),
        one("reg-b", "fp-b", "native-b"),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let b = attach_shared(&fixture, "reg-b").await;
    fixture.hub.mark_offline(&b.public_id).expect("offline");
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
        .iter()
        .all(|session| session.title != "Session" || session.stale));
    // The offline instance contributes only its own stale rows, never rows
    // copied from another instance.
    let b_rows = fixture
        .hub
        .sessions(&device(PHONE), &b.public_id)
        .expect("b");
    for row in b_rows.sessions {
        assert_eq!(row.title, "Session");
        assert!(row.stale);
    }
}

#[tokio::test]
async fn offline_instance_clears_stale_live_execution_status_fields() {
    let mut active_session = session("native-run", "Running Session", true, true, None);
    active_session.running = true;
    active_session.queued_prompts = 2;
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-run",
        "Runner",
        "fp-run",
        isolated_store(),
    )
    .with_send()
    .with_session(active_session)])
    .await;
    let inst = attach_shared(&fixture, "reg-run").await;

    let online = fixture
        .hub
        .sessions(&device(PHONE), &inst.public_id)
        .expect("online sessions");
    assert_eq!(online.sessions.len(), 1);
    assert!(online.sessions[0].running);
    assert_eq!(online.sessions[0].queued_prompts, 2);

    fixture.hub.mark_offline(&inst.public_id).expect("offline");

    let offline = fixture
        .hub
        .sessions(&device(PHONE), &inst.public_id)
        .expect("offline sessions");
    assert_eq!(offline.sessions.len(), 1);
    assert!(
        !offline.sessions[0].running,
        "offline agent must not report stale running=true"
    );
    assert_eq!(
        offline.sessions[0].queued_prompts, 0,
        "offline agent must not report stale queued_prompts"
    );
    assert!(
        !offline.sessions[0].needs_confirmation,
        "offline agent must not report needs_confirmation"
    );
}

#[tokio::test]
async fn ac25_cold_first_page_rows_are_live_for_attachments_and_approvals() {
    use whalerein_hub::NativeAttachmentRef;

    let spec = SyntheticInstanceSpec::new("reg-a", "A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-a", "Session", true, true, None))
        .with_approval(approval_fixture("approval-1", "native-a", "guard-1"))
        .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec());
    let fixture = fixture(vec![spec]).await;
    let instance = attach(&fixture, "reg-a").await;
    fixture
        .hub
        .set_checked(&instance.public_id, true)
        .expect("check");
    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::StallAfterFirst);
    assert!(!fixture.hub.inventory_present(&instance.public_id).unwrap());

    // A cold inventory fetches one live page synchronously and backfills the
    // rest asynchronously. The rows on that page were just observed from the
    // source, so they must be usable while the backfill is still running.
    let refresh = fixture
        .hub
        .refresh_inventory_first_page(&instance.public_id)
        .await
        .expect("cold first page");
    assert_eq!(refresh.reason, "partial");
    assert!(!refresh.replaced_membership);

    let sessions = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    assert_eq!(sessions.sessions.len(), 1);
    let session = session_id(&sessions);

    let opened = fixture
        .hub
        .attachment_open(
            &device(PHONE),
            session.as_str(),
            &NativeAttachmentRef {
                attachment_id: "att-1".into(),
                media_type: "text/plain".into(),
                width: None,
                height: None,
                bytes: None,
                name: Some("note.txt".into()),
            },
        )
        .await;
    assert!(
        opened.is_ok(),
        "a session served by the cold first page must remain usable: {opened:?}"
    );

    let approvals = fixture
        .hub
        .approvals(&device(PHONE), Some(&session))
        .await
        .expect("approval list for a freshly listed session");
    assert_eq!(approvals.len(), 1, "the pending approval must be visible");

    assert!(
        !sessions.sessions[0].stale,
        "a row observed on the cold first page must not be marked stale"
    );
}

#[tokio::test]
async fn ac25_inventory_state_change_advances_catalog_generation() {
    let fixture = fixture(vec![one("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let before = fixture
        .hub
        .catalog(&device(PHONE))
        .expect("catalog before partial inventory");
    assert_eq!(before.instances.len(), 1);
    assert_eq!(before.instances[0].availability, Availability::Online);

    fixture
        .adapter
        .set_inventory_mode("reg-a", InventoryMode::Partial);
    let refresh = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("partial refresh");
    assert_eq!(refresh.reason, "partial");
    assert!(!refresh.replaced_membership);

    let after = fixture
        .hub
        .catalog(&device(PHONE))
        .expect("catalog after partial inventory");
    assert_eq!(after.instances.len(), 1);
    assert_eq!(
        after.instances[0].availability,
        Availability::Stale,
        "a partial inventory marks the checked Agent stale"
    );
    assert!(
        after.visibility_generation > before.visibility_generation,
        "the catalog-visible Online to Stale change must advance the generation: {} -> {}",
        before.visibility_generation,
        after.visibility_generation
    );
}
