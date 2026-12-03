mod common;

use whalerein_hub::{
    CatalogSelection, OperationKind, OperationPayload, OperationTarget, ReceiptState, Rights,
    RoutedOperation, SyntheticInstanceSpec,
};

use common::*;

fn sendable(registration: &str, fingerprint: &str, native: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_send()
        .with_session(session(native, "Session", true, true, None))
}

#[tokio::test]
async fn ac12_catalog_selection_reports_zero_one_and_multiple_targets() {
    let fixture = fixture(vec![
        sendable("reg-a", "fp-a", "native-a"),
        sendable("reg-b", "fp-b", "native-b"),
    ])
    .await;
    assert_eq!(
        fixture
            .hub
            .catalog(&device(PHONE))
            .expect("catalog")
            .selection,
        CatalogSelection::Unavailable
    );
    let a = attach_shared(&fixture, "reg-a").await;
    assert_eq!(
        fixture
            .hub
            .catalog(&device(PHONE))
            .expect("catalog")
            .selection,
        CatalogSelection::Single(a.public_id.clone())
    );
    attach_shared(&fixture, "reg-b").await;
    assert_eq!(
        fixture
            .hub
            .catalog(&device(PHONE))
            .expect("catalog")
            .selection,
        CatalogSelection::Multiple
    );
}

#[tokio::test]
async fn ac12_protocol_mismatch_is_rejected_before_discovery_or_dispatch() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .expect("sessions"),
    );
    let mut operation = send_op(&session, "hello", "op-protocol");
    operation.protocol_version = whalerein_hub::CURRENT_PROTOCOL_VERSION + 1;
    let receipt = fixture
        .hub
        .dispatch(&device(PHONE), operation)
        .await
        .expect("denied");
    assert_eq!(receipt.state, ReceiptState::Denied);
    assert_eq!(receipt.detail.as_deref(), Some("protocol_mismatch"));
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    assert!(fixture
        .hub
        .recover(&device(PHONE), "op-protocol")
        .expect("recover")
        .is_none());
}

#[tokio::test]
async fn ac12_absent_capability_is_a_typed_rejection_before_native_dispatch() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "Observation", "fp-a", isolated_store())
            .observation_only()
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Sender", "fp-b", isolated_store())
            .with_send()
            .with_session(session("native-b", "B", true, true, None)),
    ])
    .await;
    let a = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &a.public_id)
            .expect("sessions"),
    );
    let rejected = fixture
        .hub
        .dispatch(&device(PHONE), send_op(&session, "nope", "op-cap"))
        .await
        .expect("rejected");
    assert_eq!(rejected.state, ReceiptState::Rejected);
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    let models = fixture
        .hub
        .dispatch(&device(PHONE), models_op(&session, "op-models"))
        .await
        .expect("rejected models");
    assert_eq!(models.state, ReceiptState::Rejected);
}

#[tokio::test]
async fn ac12_catalog_and_sessions_require_read_rights() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    fixture
        .hub
        .admit_cloud_device(
            &device("no-read"),
            key("no-read"),
            Rights {
                command: true,
                ..Rights::NONE
            },
        )
        .expect("grant");
    let a = attach_shared(&fixture, "reg-a").await;
    assert!(fixture.hub.catalog(&device("no-read")).is_err());
    assert!(fixture
        .hub
        .sessions(&device("no-read"), &a.public_id)
        .is_err());
}

#[tokio::test]
async fn ac12_unclassified_operation_is_denied_before_dispatch() {
    let fixture = fixture(vec![sendable("reg-a", "fp-a", "native-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let operation = RoutedOperation {
        operation_id: "op-unknown".to_string(),
        protocol_version: whalerein_hub::CURRENT_PROTOCOL_VERSION,
        target: OperationTarget::Instance(instance.public_id.clone()),
        kind: OperationKind::Unknown("future_operation".to_string()),
        payload: OperationPayload::None,
        deadline_ms: 1_000,
    };
    let receipt = fixture
        .hub
        .dispatch(&device(PHONE), operation)
        .await
        .expect("denied");
    assert_eq!(receipt.state, ReceiptState::Denied);
    assert_eq!(receipt.detail.as_deref(), Some("unclassified_operation"));
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
}

#[tokio::test]
async fn ac12_models_are_source_specific_and_capability_gated() {
    let fixture = fixture(vec![
        SyntheticInstanceSpec::new("reg-a", "With models", "fp-a", isolated_store())
            .with_send()
            .with_models()
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-b", "Without models", "fp-b", isolated_store())
            .with_send()
            .with_session(session("native-b", "B", true, true, None)),
    ])
    .await;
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
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), models_op(&session_a, "op-models-a"))
            .await
            .expect("models a")
            .state,
        ReceiptState::Confirmed
    );
    assert_eq!(
        fixture
            .hub
            .dispatch(&device(PHONE), models_op(&session_b, "op-models-b"))
            .await
            .expect("models b")
            .state,
        ReceiptState::Rejected
    );
}
