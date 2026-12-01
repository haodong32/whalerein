mod common;
use common::*;
use whalerein_hub::{synthetic::session, NativeAttachmentRef, StoreKind, SyntheticInstanceSpec};

fn native(id: &str) -> NativeAttachmentRef {
    NativeAttachmentRef {
        attachment_id: id.into(),
        media_type: "text/plain".into(),
        width: None,
        height: None,
        bytes: None,
        name: None,
    }
}

#[tokio::test]
async fn attachment_open_pull_and_close_are_scoped_queries() {
    let spec = SyntheticInstanceSpec::new("reg-a", "A", "fp-a", StoreKind::Isolated)
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-a").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .unwrap(),
    );
    let opened = fixture
        .hub
        .attachment_open(&device(PHONE), session.as_str(), &native("att-1"))
        .await
        .unwrap();
    assert_eq!(opened.size, 5);
    let chunk = fixture
        .hub
        .attachment_pull(&device(PHONE), &opened.handle, 0, 4)
        .await
        .unwrap();
    assert_eq!(chunk.data, b"hell");
    assert!(!chunk.final_chunk);
    let tail = fixture
        .hub
        .attachment_pull(&device(PHONE), &opened.handle, 4, 64)
        .await
        .unwrap();
    assert_eq!(tail.data, b"o");
    assert!(tail.final_chunk);
    fixture
        .hub
        .attachment_close(&device(PHONE), &opened.handle, false)
        .await
        .unwrap();
}

#[tokio::test]
async fn attachment_capability_and_device_are_checked() {
    let spec = SyntheticInstanceSpec::new("reg-b", "B", "fp-b", StoreKind::Isolated)
        .with_session(session("native-1", "One", true, true, None))
        .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-b").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .unwrap(),
    );
    assert!(fixture
        .hub
        .attachment_open(&device(PHONE), session.as_str(), &native("att-1"))
        .await
        .is_err());
    assert!(fixture
        .hub
        .attachment_pull(&device(PHONE), "missing", 0, 1)
        .await
        .is_err());
}

#[tokio::test]
async fn attachment_scope_is_rechecked_after_sharing_changes() {
    let spec = SyntheticInstanceSpec::new("reg-c", "C", "fp-c", StoreKind::Isolated)
        .with_send()
        .with_session(session("native-1", "One", true, true, None))
        .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec());
    let fixture = fixture(vec![spec]).await;
    let instance = attach_shared(&fixture, "reg-c").await;
    let session = session_id(
        &fixture
            .hub
            .sessions(&device(PHONE), &instance.public_id)
            .unwrap(),
    );
    let opened = fixture
        .hub
        .attachment_open(&device(PHONE), session.as_str(), &native("att-1"))
        .await
        .unwrap();
    fixture.hub.set_checked(&instance.public_id, false).unwrap();
    assert!(fixture
        .hub
        .attachment_pull(&device(PHONE), &opened.handle, 0, 1)
        .await
        .is_err());
    assert!(fixture
        .hub
        .attachment_open(&device(PHONE), session.as_str(), &native("att-1"))
        .await
        .is_err());
}
