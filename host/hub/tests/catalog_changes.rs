mod common;

use std::time::Duration;

use tokio::sync::broadcast;
use whalerein_hub::{Availability, RoutedEvent, SourceEvent, SyntheticInstanceSpec};

use common::*;

/// Wait for one best-effort catalog invalidation, bounded so a missing signal
/// fails the test instead of hanging.
async fn next_catalog_change(changes: &mut broadcast::Receiver<()>, timeout: Duration) -> bool {
    matches!(
        tokio::time::timeout(timeout, changes.recv()).await,
        Ok(Ok(()))
    )
}

/// Drain signals emitted before the observed action so a later assertion only
/// reflects that action.
fn drain(changes: &mut broadcast::Receiver<()>) {
    while changes.try_recv().is_ok() {}
}

fn one_agent() -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", isolated_store())
        .with_send()
        .with_session(session("native-a", "A", true, true, None))
}

#[tokio::test]
async fn sharing_toggle_announces_catalog_change() {
    let fixture = fixture(vec![one_agent()]).await;
    let instance = attach(&fixture, "reg-a").await;
    let mut changes = fixture.hub.subscribe_catalog_changes();
    drain(&mut changes);

    // Enabling sharing makes the Agent and its sessions visible to devices.
    fixture
        .hub
        .set_checked(&instance.public_id, true)
        .expect("enable sharing");
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "enabling sharing must announce the catalog change"
    );
    drain(&mut changes);

    // Disabling sharing removes the Agent and deactivates every session.
    fixture
        .hub
        .set_checked(&instance.public_id, false)
        .expect("disable sharing");
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "disabling sharing must announce the catalog change"
    );
}

#[tokio::test]
async fn conflict_resolution_announces_availability_change() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("run-a", "Web", "endpoint-a", isolated_store())
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("run-b", "Web", "endpoint-b", isolated_store())
            .with_session(session("native-b", "B", true, true, None)),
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
    let mut changes = fixture.hub.subscribe_catalog_changes();

    // Both incarnations disappear; probing resolves the conflict to Offline,
    // which is an availability change devices can observe in the catalog.
    fixture.adapter.set_incarnation("run-a", "closed");
    fixture.adapter.set_incarnation("run-b", "closed");
    fixture
        .hub
        .resolve_agent_conflict(&first.public_id)
        .await
        .expect("resolve conflict");
    let catalog = fixture.hub.catalog(&device(PHONE)).expect("catalog");
    assert_eq!(catalog.instances.len(), 1);
    assert_eq!(
        catalog.instances[0].availability,
        Availability::Offline,
        "the conflict must resolve to an observable availability change"
    );
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "resolving a conflict must announce the availability change"
    );
}

#[tokio::test]
async fn discovered_inventory_change_announces_once_and_steady_refresh_is_quiet() {
    let fixture = fixture(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "Instance A",
        "fp-a",
        isolated_store(),
    )
    .with_session(session("first", "First", true, true, None))])
    .await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let mut changes = fixture.hub.subscribe_catalog_changes();
    drain(&mut changes);

    // A session created outside the Hub reaches the catalog only through an
    // inventory refresh; devices must be told to re-list.
    fixture
        .adapter
        .set_inventory("reg-a", vec![session("second", "Second", true, true, None)]);
    let refresh = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("refresh");
    assert!(refresh.replaced_membership);
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "a discovered inventory change must announce the catalog change"
    );
    drain(&mut changes);

    // Re-applying the same inventory is catalog-quiet: a client reconcile
    // triggers another refresh, so emitting here would keep the loop alive.
    let steady = fixture
        .hub
        .refresh_inventory(&instance.public_id)
        .await
        .expect("steady refresh");
    assert!(steady.replaced_membership);
    assert!(
        !next_catalog_change(&mut changes, Duration::from_millis(300)).await,
        "a refresh that changes no catalog-visible state must stay quiet"
    );
}

#[tokio::test]
async fn replacing_the_active_incarnation_announces_catalog_change() {
    let fixture = fixture(vec![one_agent()]).await;
    let first = attach_shared(&fixture, "reg-a").await;
    assert_eq!(first.incarnation, "inc-1");
    let mut changes = fixture.hub.subscribe_catalog_changes();
    drain(&mut changes);

    // A new process for the same profile replaces the live incarnation while
    // both states are `Online`; the public instance id and session set change.
    fixture.adapter.set_incarnation("reg-a", "inc-2");
    let candidate = fixture.adapter.candidate("reg-a").expect("candidate");
    let second = fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("reattach");
    assert_eq!(second.public_id, first.public_id);
    assert_eq!(second.availability, Availability::Online);
    assert_eq!(second.incarnation, "inc-2");
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "replacing the active incarnation must announce the catalog change"
    );
}

#[tokio::test]
async fn watch_question_lifecycle_announces_catalog_changes() {
    let fixture = fixture(vec![one_agent()]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut events = watch_session(&fixture.hub, &device(PHONE), &session).await;
    let mut changes = fixture.hub.subscribe_catalog_changes();
    drain(&mut changes);

    // Control: a pending approval already announces its confirmation-state
    // change.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::ApprovalRequested(approval_fixture("approval-1", "native-a", "guard-1")),
    );
    let _ = next_approval(&mut events).await;
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "a pending approval must announce its confirmation-state change"
    );
    drain(&mut changes);

    // A pending question changes the same device-visible `needs_confirmation`
    // catalog state, so it must announce an invalidation as well.
    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionRequested(question_fixture("question-1", "native-a", "q-guard")),
    );
    let _ = next_question(&mut events).await;
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "a pending question must announce its confirmation-state change"
    );
    drain(&mut changes);

    fixture.adapter.emit(
        "reg-a",
        SourceEvent::QuestionResolved {
            native_id: "question-1".into(),
        },
    );
    loop {
        match next_event(&mut events, Duration::from_secs(2)).await {
            Some(RoutedEvent::QuestionResolved { .. }) => break,
            Some(_) => continue,
            None => panic!("question resolution event did not arrive"),
        }
    }
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "a resolved question must announce its confirmation-state change"
    );
}

#[tokio::test]
async fn listing_pending_approvals_announces_new_confirmation_state() {
    // An approval requested while no Device was watching is materialized in
    // the Host alias tables only when a Device lists approvals. The session's
    // device-visible `needs_confirmation` state changes at that moment, so
    // connected session lists must be invalidated as with a watch event.
    let fixture = fixture(vec![one_agent().with_approval(approval_fixture(
        "approval-1",
        "native-a",
        "guard-1",
    ))])
    .await;
    let _instance = attach_shared(&fixture, "reg-a").await;
    let mut changes = fixture.hub.subscribe_catalog_changes();
    drain(&mut changes);

    let approvals = fixture
        .hub
        .approvals(&device(PHONE), None)
        .await
        .expect("approvals");
    assert_eq!(approvals.len(), 1, "the pending approval is listed");
    assert!(
        fixture
            .hub
            .sessions(&device(PHONE), &_instance.public_id)
            .expect("sessions")
            .sessions
            .iter()
            .any(|session| session.needs_confirmation),
        "listing the pending approval marks the session as needing confirmation"
    );
    assert!(
        next_catalog_change(&mut changes, Duration::from_secs(1)).await,
        "materializing a pending approval must announce the session's confirmation state"
    );
}
