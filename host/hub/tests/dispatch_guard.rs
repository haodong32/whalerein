//! Dispatch admission guards that never reach a native source.

mod common;

use common::{cloud_authority, device, key, op};
use whalerein_hub::{
    Hub, HubConfig, HubError, OperationKind, OperationPayload, OperationTarget, PublicSessionId,
    Rights, ServiceMode,
};

fn session() -> PublicSessionId {
    PublicSessionId::from_hex("01".repeat(16)).unwrap()
}

#[tokio::test]
async fn dispatch_without_a_grant_is_unauthorized() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .unwrap();
    let operation = op(
        "op-no-grant",
        OperationTarget::Session(session()),
        OperationKind::Send,
        OperationPayload::SendText {
            text: "fixture".into(),
            images: Vec::new(),
        },
    );
    assert!(matches!(
        hub.dispatch(&device("stranger"), operation).await,
        Err(HubError::Unauthorized)
    ));
}

#[tokio::test]
async fn dispatch_guards_map_to_stable_receipt_details() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .unwrap();
    let phone = device("phone");
    hub.admit_cloud_device(&phone, key("phone"), Rights::NONE)
        .unwrap();

    let mut mismatched = op(
        "op-protocol",
        OperationTarget::Session(session()),
        OperationKind::Send,
        OperationPayload::SendText {
            text: "fixture".into(),
            images: Vec::new(),
        },
    );
    mismatched.protocol_version = whalerein_hub::CURRENT_PROTOCOL_VERSION + 1;
    let receipt = hub.dispatch(&phone, mismatched).await.unwrap();
    assert_eq!(receipt.detail.as_deref(), Some("protocol_mismatch"));

    let unclassified = op(
        "op-unknown",
        OperationTarget::Session(session()),
        OperationKind::Unknown("future_operation".into()),
        OperationPayload::ListModels,
    );
    let receipt = hub.dispatch(&phone, unclassified).await.unwrap();
    assert_eq!(receipt.detail.as_deref(), Some("unclassified_operation"));

    let denied = op(
        "op-right",
        OperationTarget::Session(session()),
        OperationKind::Send,
        OperationPayload::SendText {
            text: "fixture".into(),
            images: Vec::new(),
        },
    );
    let receipt = hub.dispatch(&phone, denied).await.unwrap();
    assert_eq!(receipt.detail.as_deref(), Some("right_denied"));

    let mismatched_payload = op(
        "op-payload",
        OperationTarget::Session(session()),
        OperationKind::Send,
        OperationPayload::ListModels,
    );
    let owner = device("owner");
    hub.admit_cloud_device(&owner, key("owner"), Rights::FULL)
        .unwrap();
    assert!(matches!(
        hub.dispatch(&owner, mismatched_payload).await,
        Err(HubError::InvalidRequest(_))
    ));

    hub.close();
    assert!(hub.is_closed());
    assert!(matches!(
        hub.dispatch(
            &phone,
            op(
                "op-closed",
                OperationTarget::Session(session()),
                OperationKind::Send,
                OperationPayload::SendText {
                    text: "fixture".into(),
                    images: Vec::new(),
                },
            ),
        )
        .await,
        Err(HubError::Closed)
    ));
}
