//! AC-12 session creation requires the exact logical Agent.

mod common;

use whalerein_hub::{
    OperationKind, OperationPayload, OperationTarget, ReceiptState, RoutedOperation,
    SyntheticInstanceSpec,
};

use common::*;

fn creatable(registration: &str, fingerprint: &str) -> SyntheticInstanceSpec {
    SyntheticInstanceSpec::new(registration, registration, fingerprint, isolated_store())
        .with_create()
        .with_session(session("existing", "Existing", true, true, None))
}

fn create_op(id: &str, target: OperationTarget) -> RoutedOperation {
    op(
        id,
        target,
        OperationKind::CreateSession,
        OperationPayload::Create {
            preferred_session: None,
            cwd: Some("/tmp".into()),
            workspace: None,
            preset: None,
        },
    )
}

#[tokio::test]
async fn ac12_create_without_an_agent_is_invalid() {
    let fixture = fixture(vec![]).await;
    let receipt = fixture
        .hub
        .dispatch(&device(PHONE), create_op("op-none", OperationTarget::Auto))
        .await
        .expect("dispatch");
    assert_eq!(receipt.state, ReceiptState::Denied);
    assert_eq!(receipt.detail.as_deref(), Some("invalid_request"));
}

#[tokio::test]
async fn ac12_create_with_one_agent_requires_and_records_its_id() {
    let fixture = fixture(vec![creatable("reg-a", "fp-a")]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let receipt = fixture
        .hub
        .dispatch(
            &device(PHONE),
            create_op(
                "op-one",
                OperationTarget::Instance(instance.public_id.clone()),
            ),
        )
        .await
        .expect("dispatch");
    assert_eq!(receipt.state, ReceiptState::Confirmed, "{receipt:?}");
    let created = receipt
        .result
        .as_ref()
        .and_then(|value| value.get("session_id"))
        .and_then(|value| value.as_str())
        .expect("created session id");
    assert_eq!(
        receipt.instance.as_deref(),
        Some(instance.public_id.as_str())
    );
    let sessions = fixture
        .hub
        .sessions(&device(PHONE), &instance.public_id)
        .expect("sessions");
    assert!(
        sessions
            .sessions
            .iter()
            .any(|session| session.session_id.as_str() == created),
        "created session must be visible"
    );
}

#[tokio::test]
async fn ac12_create_with_several_instances_requires_a_selection() {
    let fixture = fixture(vec![creatable("reg-a", "fp-a"), creatable("reg-b", "fp-b")]).await;
    let a = attach_shared(&fixture, "reg-a").await;
    attach_shared(&fixture, "reg-b").await;
    let receipt = fixture
        .hub
        .dispatch(&device(PHONE), create_op("op-many", OperationTarget::Auto))
        .await
        .expect("dispatch");
    assert_eq!(receipt.state, ReceiptState::Denied);
    assert_eq!(receipt.detail.as_deref(), Some("invalid_request"));
    assert_eq!(fixture.adapter.execute_count("reg-a"), 0);
    assert_eq!(fixture.adapter.execute_count("reg-b"), 0);

    let receipt = fixture
        .hub
        .dispatch(
            &device(PHONE),
            create_op(
                "op-explicit",
                OperationTarget::Instance(a.public_id.clone()),
            ),
        )
        .await
        .expect("dispatch");
    assert_eq!(receipt.state, ReceiptState::Confirmed, "{receipt:?}");
    let created = receipt
        .result
        .as_ref()
        .and_then(|value| value.get("session_id"))
        .and_then(|value| value.as_str())
        .expect("created session id");
    let a_sessions = fixture
        .hub
        .sessions(&device(PHONE), &a.public_id)
        .expect("a sessions");
    assert!(a_sessions
        .sessions
        .iter()
        .any(|session| session.session_id.as_str() == created));
    let b = fixture
        .hub
        .owner_catalog()
        .expect("catalog")
        .into_iter()
        .find(|instance| instance.public_id != a.public_id)
        .expect("second instance");
    let b_sessions = fixture
        .hub
        .sessions(&device(PHONE), &b.public_id)
        .expect("b sessions");
    assert!(!b_sessions
        .sessions
        .iter()
        .any(|session| session.session_id.as_str() == created));
}
