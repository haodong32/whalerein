#![allow(dead_code, unused_imports)]

//! Shared integration fixtures for the Hub host core.

use std::sync::Arc;
use std::time::Duration;

use tempfile::TempDir;
use tokio::sync::mpsc;
use whalerein_hub::{
    approval_digest_v2, digest_hex, util::now_unix_ms, ApprovalRequest, AuthorityId, Decision,
    DeviceId, HistoryCursor, HistoryMessage, Hub, HubConfig, IsolationConfig, OperationKind,
    OperationPayload, OperationReceipt, OperationTarget, PublicApprovalId, PublicQuestionId,
    PublicSessionId, QuestionAnswer, QuestionOption, QuestionRequest, Rights, RoutedApproval,
    RoutedEvent, RoutedOperation, ServiceMode, StoreKind,
};

pub use whalerein_hub::synthetic::{
    session, Gate, InventoryMode, SyntheticAdapter, SyntheticInstanceSpec,
};

pub const PRODUCT: &str = "synthetic";
pub const PHONE: &str = "phone";

pub fn cloud_authority() -> AuthorityId {
    AuthorityId::cloud("acct", "ws").expect("cloud authority")
}

pub fn other_authority() -> AuthorityId {
    AuthorityId::cloud("acct", "other-ws").expect("cloud authority")
}

pub fn standalone_authority() -> AuthorityId {
    AuthorityId::standalone("install-1").expect("standalone authority")
}

pub fn device(id: &str) -> DeviceId {
    DeviceId::parse(id).expect("device id")
}

pub fn key(id: &str) -> whalerein_hub::PublicKeyRef {
    whalerein_hub::PublicKeyRef::from_public_key(id.as_bytes())
}

pub struct Fixture {
    pub dir: TempDir,
    pub hub: Arc<Hub>,
    pub adapter: Arc<SyntheticAdapter>,
}

pub async fn fixture(specs: Vec<SyntheticInstanceSpec>) -> Fixture {
    fixture_with(specs, IsolationConfig::default()).await
}

pub async fn fixture_with(specs: Vec<SyntheticInstanceSpec>, limits: IsolationConfig) -> Fixture {
    let dir = tempfile::tempdir().expect("temp dir");
    let hub = Hub::open_with_limits(HubConfig::new(dir.path()), limits).expect("open hub");
    hub.set_authority(cloud_authority(), ServiceMode::Cloud)
        .expect("set authority");
    let adapter = Arc::new(SyntheticAdapter::new(specs));
    hub.register_adapter(adapter.clone())
        .expect("register adapter");
    hub.admit_cloud_device(&device(PHONE), key(PHONE), Rights::FULL)
        .expect("admit phone");
    Fixture { dir, hub, adapter }
}

pub async fn attach(fixture: &Fixture, registration: &str) -> whalerein_hub::RegisteredInstance {
    let candidate = fixture
        .adapter
        .candidate(registration)
        .expect("synthetic candidate");
    fixture
        .hub
        .attach_candidate(PRODUCT, &candidate)
        .await
        .expect("attach")
}

pub async fn share(hub: &Hub, instance: &str) {
    hub.set_checked(instance, true).expect("check instance");
    hub.refresh_inventory(instance).await.expect("refresh");
}

pub async fn attach_shared(
    fixture: &Fixture,
    registration: &str,
) -> whalerein_hub::RegisteredInstance {
    let instance = attach(fixture, registration).await;
    share(&fixture.hub, &instance.public_id).await;
    instance
}

pub fn session_id(list: &whalerein_hub::SessionList) -> PublicSessionId {
    list.sessions
        .first()
        .expect("at least one visible session")
        .session_id
        .clone()
}

pub fn op(
    id: &str,
    target: OperationTarget,
    kind: OperationKind,
    payload: OperationPayload,
) -> RoutedOperation {
    RoutedOperation {
        operation_id: id.to_string(),
        protocol_version: whalerein_hub::CURRENT_PROTOCOL_VERSION,
        target,
        kind,
        payload,
        deadline_ms: 5_000,
    }
}

pub fn send_op(session: &PublicSessionId, text: &str, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::Send,
        OperationPayload::SendText {
            text: text.to_string(),
            images: Vec::new(),
        },
    )
}

pub fn read_op(session: &PublicSessionId, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::ReadHistory,
        OperationPayload::ReadHistory {
            cut: None,
            cursor: None,
            limit: 50,
            max_bytes: 0,
            exact: None,
        },
    )
}

pub fn history_op(session: &PublicSessionId, cursor: Option<&str>, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::ReadHistory,
        OperationPayload::ReadHistory {
            cut: None,
            cursor: cursor.map(|value| HistoryCursor(value.to_string())),
            limit: 50,
            max_bytes: 0,
            exact: None,
        },
    )
}

pub fn interrupt_op(session: &PublicSessionId, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::Interrupt,
        OperationPayload::Interrupt { turn: None },
    )
}

pub fn fork_op(session: &PublicSessionId, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::Fork,
        OperationPayload::Fork { from_turn: None },
    )
}

pub fn models_op(session: &PublicSessionId, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::ListModels,
        OperationPayload::ListModels,
    )
}

pub fn approval_op(
    approval: &RoutedApproval,
    decision: Decision,
    digest: &str,
    version: i64,
    id: &str,
) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(approval.session.clone()),
        OperationKind::Approve,
        OperationPayload::Approval {
            public_id: approval.approval_id.clone(),
            decision,
            digest_hex: digest.to_string(),
            version,
        },
    )
}

pub fn question_op(
    question_id: &PublicQuestionId,
    session: &PublicSessionId,
    answer: QuestionAnswer,
    id: &str,
) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::AnswerQuestion,
        OperationPayload::Question {
            public_id: question_id.clone(),
            answer,
        },
    )
}

pub fn attachment_open_op(
    session: &PublicSessionId,
    attachment: &str,
    id: &str,
) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::AttachmentOpen,
        OperationPayload::AttachmentOpen {
            attachment: attachment.to_string(),
        },
    )
}

pub fn attachment_pull_op(
    session: &PublicSessionId,
    handle: &str,
    offset: u64,
    len: u32,
    id: &str,
) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::AttachmentPull,
        OperationPayload::AttachmentPull {
            handle: handle.to_string(),
            offset,
            len,
        },
    )
}

pub fn attachment_close_op(session: &PublicSessionId, handle: &str, id: &str) -> RoutedOperation {
    op(
        id,
        OperationTarget::Session(session.clone()),
        OperationKind::AttachmentClose,
        OperationPayload::AttachmentClose {
            handle: handle.to_string(),
        },
    )
}

pub fn approval_fixture(native_id: &str, session: &str, guard: &str) -> ApprovalRequest {
    ApprovalRequest {
        native_id: native_id.to_string(),
        session: whalerein_hub::NativeSessionId(session.to_string()),
        turn: None,
        tool_name: "bash".to_string(),
        call_id: format!("call-{native_id}"),
        reason: "needs review".to_string(),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: guard.to_string(),
    }
}

pub fn question_fixture(native_id: &str, session: &str, guard: &str) -> QuestionRequest {
    QuestionRequest {
        native_id: native_id.to_string(),
        session: whalerein_hub::NativeSessionId(session.to_string()),
        turn: None,
        prompt: "Which one?".to_string(),
        options: vec![
            QuestionOption {
                id: "a".to_string(),
                label: "A".to_string(),
            },
            QuestionOption {
                id: "b".to_string(),
                label: "B".to_string(),
            },
        ],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: guard.to_string(),
    }
}

pub fn approval_digest(approval: &RoutedApproval) -> String {
    digest_hex(&approval_digest_v2(
        approval.approval_id.as_str(),
        approval.session.as_str(),
        &approval.tool_name,
        &approval.call_id,
        &approval.reason,
        "",
        "",
        "",
        "unavailable",
        approval.version,
        approval.expires_at_unix_ms,
    ))
}

pub async fn watch_session(
    hub: &Hub,
    device: &DeviceId,
    session: &PublicSessionId,
) -> mpsc::Receiver<RoutedEvent> {
    hub.watch(device, session)
        .await
        .expect("watch session")
        .events
}

pub async fn next_event(
    receiver: &mut mpsc::Receiver<RoutedEvent>,
    timeout: Duration,
) -> Option<RoutedEvent> {
    tokio::time::timeout(timeout, receiver.recv())
        .await
        .ok()
        .flatten()
}

pub async fn next_approval(receiver: &mut mpsc::Receiver<RoutedEvent>) -> RoutedApproval {
    loop {
        match next_event(receiver, Duration::from_secs(2)).await {
            Some(RoutedEvent::ApprovalRequested { approval, .. }) => return approval,
            Some(_) => continue,
            None => panic!("approval event did not arrive"),
        }
    }
}

pub async fn next_question(
    receiver: &mut mpsc::Receiver<RoutedEvent>,
) -> whalerein_hub::RoutedQuestion {
    loop {
        match next_event(receiver, Duration::from_secs(2)).await {
            Some(RoutedEvent::QuestionRequested { question, .. }) => return question,
            Some(_) => continue,
            None => panic!("question event did not arrive"),
        }
    }
}

pub fn confirmed(receipt: &OperationReceipt) -> bool {
    receipt.state == whalerein_hub::ReceiptState::Confirmed
}

pub fn history_messages(count: usize) -> Vec<HistoryMessage> {
    (0..count)
        .map(|index| HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: format!("message-{index}"),
            delivery_id: None,
            role: if index % 2 == 0 { "user" } else { "assistant" }.to_string(),
            text: format!("message {index}"),
            blocks: Vec::new(),
        })
        .collect()
}

pub fn isolated_store() -> StoreKind {
    StoreKind::Isolated
}

pub fn shared_store(store_id: &str) -> StoreKind {
    StoreKind::Shared {
        store_id: store_id.to_string(),
        opt_in: false,
    }
}

pub fn debug_public_id(approval: &PublicApprovalId) -> &str {
    approval.as_str()
}
