//! Property-based stateful invariant tests for Core stores.
//!
//! Each suite generates arbitrary interleaved action sequences and asserts
//! store-level invariants after every step.

use std::collections::HashSet;

use proptest::prelude::*;

use crate::api::{CommandHandle, HistoryContinuity, HistorySnapshot, OnlineStatus};
use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppDeliveryChoice, AppPairingOutcome, AppPairingPrompt, CloudAccountProfile,
    CloudAccountSessionInfo, CloudConnectOutcome, CloudDirectoryHostEntry, CloudHostAccess,
    CloudSnapshot, ItemState, MutationStatus, SessionRef, TransferState,
};
use crate::app_state::stores::attachments::AttachmentStore;
use crate::app_state::stores::cloud::CloudStore;
use crate::app_state::stores::conversation::ConversationStore;
use crate::app_state::stores::pairing::PairingStore;
use crate::app_state::stores::session_management::SessionManagementStore;
use crate::app_state::stores::shell::ShellStore;
use crate::conversation::{content_block, ContentBlock, ConversationMessage, MessageRole};
use crate::history::{HistoryPage, HistorySource};

fn cloud_account(id: &str) -> CloudAccountProfile {
    CloudAccountProfile {
        account_id: id.to_owned(),
        email: format!("{id}@example.test"),
        issuer: "https://login.example.test".to_owned(),
        subject: format!("sub-{id}"),
        workspace_id: "ws".to_owned(),
    }
}

fn cloud_session(id: &str) -> CloudAccountSessionInfo {
    CloudAccountSessionInfo {
        session_id: id.to_owned(),
        instance_id: "ios".to_owned(),
        expires_at: 100,
        state: "active".to_owned(),
    }
}

fn cloud_directory_entry(host: &str) -> CloudDirectoryHostEntry {
    CloudDirectoryHostEntry {
        host_id: host.to_owned(),
        display_name: format!("Host {host}"),
        agent_count: 1,
        connected_clients: 0,
        summary_observed_at_unix_ms: 0,
        summary_stale: false,
        enrolled: true,
        online: true,
        presence: "online".to_owned(),
        observation: "observed".to_owned(),
        enrollment_state: "enrolled".to_owned(),
        pairing_eligible: false,
        device_access: "granted".to_owned(),
        access: CloudHostAccess::Authorized { online: true },

        display_state: Default::default(),
        displayed_online: false,
        can_remove: false,
    }
}

#[derive(Debug, Clone)]
enum CloudOp {
    SignIn(u8),
    ShellRefresh(Option<u8>, bool),
    LoadSessions,
    LoadDirectory,
    ConnectStart,
    ConnectFinish,
    SignOut(bool),
    RevokeAll(bool),
}

fn cloud_op_strategy() -> impl Strategy<Value = CloudOp> {
    prop_oneof![
        (0u8..3).prop_map(CloudOp::SignIn),
        (prop::option::of(0u8..3), any::<bool>())
            .prop_map(|(acc, pending)| CloudOp::ShellRefresh(acc, pending)),
        Just(CloudOp::LoadSessions),
        Just(CloudOp::LoadDirectory),
        Just(CloudOp::ConnectStart),
        Just(CloudOp::ConnectFinish),
        any::<bool>().prop_map(CloudOp::SignOut),
        any::<bool>().prop_map(CloudOp::RevokeAll),
    ]
}

#[derive(Debug, Clone)]
enum PairingOp {
    Begin,
    Prompt(u8),
    Finish(bool),
}

fn pairing_op_strategy() -> impl Strategy<Value = PairingOp> {
    prop_oneof![
        Just(PairingOp::Begin),
        (0u8..4).prop_map(PairingOp::Prompt),
        any::<bool>().prop_map(PairingOp::Finish),
    ]
}

#[derive(Debug, Clone)]
enum ConvOp {
    Send(u8),
    ReceiptForLatest(u8),
    FailLatest,
    HistoryReplacement(u8, u8),
    RecoveredReceipt(u8, u8),
}

fn conv_op_strategy() -> impl Strategy<Value = ConvOp> {
    prop_oneof![
        (0u8..4).prop_map(ConvOp::Send),
        (0u8..4).prop_map(ConvOp::ReceiptForLatest),
        Just(ConvOp::FailLatest),
        (0u8..4, 0u8..4).prop_map(|(a, b)| ConvOp::HistoryReplacement(a, b)),
        (0u8..4, 0u8..4).prop_map(|(op, msg)| ConvOp::RecoveredReceipt(op, msg)),
    ]
}

#[derive(Debug, Clone)]
enum AttachOp {
    Begin(bool),
    Progress(bool, u64),
    Cancel(bool),
    Fail(bool),
}

fn attach_op_strategy() -> impl Strategy<Value = AttachOp> {
    prop_oneof![
        any::<bool>().prop_map(AttachOp::Begin),
        (any::<bool>(), 0u64..1000).prop_map(|(s, bytes)| AttachOp::Progress(s, bytes)),
        any::<bool>().prop_map(AttachOp::Cancel),
        any::<bool>().prop_map(AttachOp::Fail),
    ]
}

fn history_message(id: &str, text: &str, ts: i64) -> ConversationMessage {
    ConversationMessage {
        message_id: id.to_owned(),
        role: MessageRole::User,
        blocks: vec![ContentBlock {
            block_id: format!("{id}-b"),
            content: Some(content_block::Content::Text(content_block::TextContent {
                text: text.to_owned(),
            })),
        }],
        authored_at_unix_ms: ts,
        delivery_id: None,
    }
}

proptest! {
    #[test]
    fn cloud_store_never_leaks_per_account_reads_across_signout_or_account_switch(
        ops in prop::collection::vec(cloud_op_strategy(), 1..40)
    ) {
        let mut store = CloudStore::default();
        for op in ops {
            let prev_account = store.snapshot().account.map(|a| a.account_id);
            match op {
                CloudOp::SignIn(id) => {
                    let next_id = format!("acc-{id}");
                    store.account(cloud_account(&next_id));
                    let snap = store.snapshot();
                    prop_assert_eq!(snap.account.as_ref().map(|a| a.account_id.as_str()), Some(next_id.as_str()));
                    if prev_account.as_deref() != Some(next_id.as_str()) && prev_account.is_some() {
                        prop_assert!(snap.sessions.is_empty());
                        prop_assert!(snap.directory.is_empty());
                        prop_assert!(snap.connecting_host_id.is_none());
                        prop_assert!(snap.last_connect.is_none());
                        prop_assert!(snap.last_revocation_state.is_none());
                    }
                }
                CloudOp::ShellRefresh(account_opt, logout_pending) => {
                    let incoming = CloudSnapshot {
                        account: account_opt.map(|id| cloud_account(&format!("acc-{id}"))),
                        logout_pending,
                        current_session_id: account_opt.map(|id| format!("sess-{id}")),
                        ..CloudSnapshot::default()
                    };
                    store.apply_shell(incoming);
                    let snap = store.snapshot();
                    if account_opt.is_none() && !logout_pending {
                        prop_assert!(snap.account.is_none());
                        prop_assert!(snap.sessions.is_empty());
                        prop_assert!(snap.directory.is_empty());
                        prop_assert!(snap.current_session_id.is_none());
                        prop_assert!(snap.connecting_host_id.is_none());
                        prop_assert!(snap.last_connect.is_none());
                        prop_assert!(snap.last_revocation_state.is_none());
                    }
                    if let Some(id) = account_opt {
                        let next_id = format!("acc-{id}");
                        if prev_account.as_deref() != Some(next_id.as_str()) && prev_account.is_some() {
                            prop_assert!(snap.sessions.is_empty());
                            prop_assert!(snap.directory.is_empty());
                            prop_assert!(snap.connecting_host_id.is_none());
                            prop_assert!(snap.last_connect.is_none());
                            prop_assert!(snap.last_revocation_state.is_none());
                        }
                    }
                }
                CloudOp::LoadSessions => store.sessions(vec![cloud_session("s1")]),
                CloudOp::LoadDirectory => store.directory(vec![cloud_directory_entry("h1")]),
                CloudOp::ConnectStart => store.connect_started("h1"),
                CloudOp::ConnectFinish => store.connect_finished(CloudConnectOutcome {
                    operation_id: None,
                    host_id: "h1".into(),
                    device_id: "d1".into(),
                    fingerprint: "fp".into(),
                }),
                CloudOp::SignOut(pending) => {
                    store.signed_out(pending);
                    let snap = store.snapshot();
                    prop_assert!(snap.account.is_none());
                    prop_assert!(snap.sessions.is_empty());
                    prop_assert!(snap.directory.is_empty());
                    prop_assert!(snap.connecting_host_id.is_none());
                    prop_assert!(snap.last_connect.is_none());
                }
                CloudOp::RevokeAll(pending) => {
                    store.revoked(if pending { "pending" } else { "revoked" }, None);
                }
            }
            // Global invariant: signed-out state never carries an active connect attempt.
            let snap = store.snapshot();
            if snap.account.is_none() {
                prop_assert!(snap.connecting_host_id.is_none());
                prop_assert!(snap.last_connect.is_none());
            }
        }
    }

    #[test]
    fn pairing_store_never_produces_impossible_snapshot_combinations(
        ops in prop::collection::vec(pairing_op_strategy(), 1..40)
    ) {
        let mut store = PairingStore::default();
        for op in ops {
            match op {
                PairingOp::Begin => store.begin(),
                PairingOp::Prompt(id) => store.prompt(AppPairingPrompt {
                    host_id: format!("host-{id}"),
                    access_url: "https://access.test".into(),
                    fingerprint: "aa".repeat(32),
                    fingerprint_display: "AA".into(),
                    display_name: "Host".into(),
                    os_family: "macOS".into(),
                    expires_at_unix_ms: 1000,
                }),
                PairingOp::Finish(ok) => store.finish(AppPairingOutcome {
                    host_id: ok.then(|| "host-1".into()),
                    code: (!ok).then(|| "rejected".into()),
                    failure: (!ok).then_some(crate::app_state::snapshot::PairingFailure::Internal),
                }),
            }
            let snap = store.snapshot();
            if snap.prompt.is_some() {
                prop_assert!(snap.loading);
                prop_assert!(snap.outcome.is_none());
            }
            if snap.outcome.is_some() {
                prop_assert!(!snap.loading);
                prop_assert!(snap.prompt.is_none());
            }
        }
    }

    #[test]
    fn conversation_store_never_duplicates_committed_message_ids(
        ops in prop::collection::vec(conv_op_strategy(), 1..40)
    ) {
        let mut store = ConversationStore::default();
        store.open(&SessionRef::new("h1", "s1"));
        let mut ts = 10_i64;
        let mut last_client: Option<String> = None;

        for op in ops {
            ts += 1;
            match op {
                ConvOp::Send(word) => {
                    let client = store.begin_send(&format!("msg-{word}"), ts, AppDeliveryChoice::Queue);
                    store.set_send_operation_id(&client, format!("op-{word}"));
                    last_client = Some(client);
                }
                ConvOp::ReceiptForLatest(mid) => {
                    if let Some(client) = &last_client {
                        store.apply_send_receipt(
                            client,
                            &CommandHandle {
                                command_id: format!("cmd-{ts}"),
                                request_id: format!("req-{ts}"),
                                status: OnlineStatus::Succeeded,
                                message_id: Some(format!("m-{mid}")),
                                delivery_id: None,
                                model_selection: None,
                                lifecycle_receipt: None,
                                question_receipt: None,
                            },
                        );
                    }
                }
                ConvOp::FailLatest => {
                    if let Some(client) = &last_client {
                        store.fail_send(client, &AppError::from_code("timeout"));
                    }
                }
                ConvOp::HistoryReplacement(a, b) => {
                    let mut messages = vec![history_message(&format!("m-{a}"), &format!("msg-{a}"), ts)];
                    if a != b {
                        messages.push(history_message(&format!("m-{b}"), &format!("msg-{b}"), ts));
                    }
                    store.apply_history_snapshot(&HistorySnapshot {
                        page: HistoryPage {
                            source: HistorySource::Online,
                            projection: "p".into(),
                            complete: false,
                            messages,
                            activities: Vec::new(),
                            continuation: None,
                        },
                        continuity: HistoryContinuity::Replacement,
                    });
                }
                ConvOp::RecoveredReceipt(op_id, mid) => {
                    store.apply_recovered_receipt(
                        &format!("op-{op_id}"),
                        &CommandHandle {
                            command_id: format!("cmd-rec-{ts}"),
                            request_id: format!("req-rec-{ts}"),
                            status: OnlineStatus::Succeeded,
                            message_id: Some(format!("m-{mid}")),
                            delivery_id: None,
                            model_selection: None,
                            lifecycle_receipt: None,
                            question_receipt: None,
                        },
                    );
                }
            }

            let timeline = store.snapshot().timeline;
            let mut committed_ids = HashSet::new();
            let mut client_ids = HashSet::new();
            for item in &timeline {
                if item.state == ItemState::Committed {
                    prop_assert!(
                        committed_ids.insert(item.item_id.as_str()),
                        "duplicate committed item_id {} in timeline",
                        item.item_id
                    );
                } else if let Some(cid) = item.client_id.as_deref() {
                    prop_assert!(
                        client_ids.insert(cid),
                        "duplicate optimistic client_id {cid} in timeline"
                    );
                }
            }
        }
    }

    #[test]
    fn attachment_store_isolates_identical_refs_across_two_sessions(
        ops in prop::collection::vec(attach_op_strategy(), 1..40)
    ) {
        let mut store = AttachmentStore::default();
        let s_a = SessionRef::new("h1", "s-a");
        let s_b = SessionRef::new("h1", "s-b");
        let mut gen_a: Option<u64> = None;
        let mut gen_b: Option<u64> = None;

        for op in ops {
            let before_a = store.get(&s_a, "shared-ref").cloned();
            let before_b = store.get(&s_b, "shared-ref").cloned();
            let target_is_a = match op {
                AttachOp::Begin(a) | AttachOp::Progress(a, _) | AttachOp::Cancel(a) | AttachOp::Fail(a) => a,
            };
            match op {
                AttachOp::Begin(true) => {
                    if let Some(g) = store.begin_download(&s_a, "shared-ref", "f.txt", "text/plain") {
                        gen_a = Some(g);
                    }
                }
                AttachOp::Begin(false) => {
                    if let Some(g) = store.begin_download(&s_b, "shared-ref", "f.txt", "text/plain") {
                        gen_b = Some(g);
                    }
                }
                AttachOp::Progress(true, bytes) => {
                    if let Some(g) = gen_a {
                        store.progress(&s_a, "shared-ref", g, bytes, 1000);
                    }
                }
                AttachOp::Progress(false, bytes) => {
                    if let Some(g) = gen_b {
                        store.progress(&s_b, "shared-ref", g, bytes, 1000);
                    }
                }
                AttachOp::Cancel(true) => {
                    store.cancel(&s_a, "shared-ref");
                }
                AttachOp::Cancel(false) => {
                    store.cancel(&s_b, "shared-ref");
                }
                AttachOp::Fail(true) => {
                    if let Some(g) = gen_a {
                        store.fail(&s_a, "shared-ref", g, AppError::from_code("io"));
                    }
                }
                AttachOp::Fail(false) => {
                    if let Some(g) = gen_b {
                        store.fail(&s_b, "shared-ref", g, AppError::from_code("io"));
                    }
                }
            }
            // Acting on session A must never alter session B's transfer, and vice versa.
            if target_is_a {
                prop_assert_eq!(store.get(&s_b, "shared-ref").cloned(), before_b);
            } else {
                prop_assert_eq!(store.get(&s_a, "shared-ref").cloned(), before_a);
            }
            if let Some(t) = store.get(&s_a, "shared-ref") {
                prop_assert_eq!(&t.session, &s_a);
                prop_assert!(matches!(
                    t.state,
                    TransferState::Queued
                        | TransferState::Running
                        | TransferState::Completed
                        | TransferState::Failed
                        | TransferState::Cancelled
                ));
            }
        }
    }

    #[test]
    fn shell_reset_identity_always_clears_identity_and_preserves_env(
        service in "[a-z_]{3,12}",
        config_path in "/[a-z/]{3,15}",
    ) {
        let mut store = ShellStore::default();
        store.apply(crate::app_state::backend::ShellStatus {
            paired: true,
            signed_in: true,
            hosts: Vec::new(),
            recovery: Vec::new(),
            default_host: Some("h1".into()),
            last_session: None,
            connections: Vec::new(),
            service: service.clone(),
            access_origin: None,
            config_path: config_path.clone(),
            data_dir: "/data".into(),
            testing_environment: None,
            instance_id: Some("inst-1".into()),
            account_state: "signed_in".into(),
            remote_signout_pending: true,
            device_access: "ready".into(),
            cloud: CloudSnapshot {
                account: Some(cloud_account("a")),
                ..CloudSnapshot::default()
            },
            push: Default::default(),
        });
        store.set_last_revocation(Some("revoked".into()));

        store.reset_identity();
        let snap = store.snapshot();
        prop_assert_eq!(snap.service, service);
        prop_assert_eq!(snap.config_path, config_path);
        prop_assert_eq!(snap.data_dir, "/data");
        prop_assert!(snap.hosts.is_empty());
        prop_assert!(snap.active_host.is_none());
        prop_assert!(snap.default_host.is_none());
        prop_assert!(snap.last_revocation_state.is_none());
        // A device forget or revoke retires the Host pairing, not the Cloud
        // account, so the account state is preserved.
        prop_assert!(snap.remote_signout_pending);
        prop_assert_eq!(snap.account_state, "signed_in");
        prop_assert_eq!(snap.cloud.account.expect("account is kept").account_id, "a");
    }

    #[test]
    fn session_management_fence_drops_stale_tokens_after_scope_switch(
        host_a in "[a-z]{3,6}",
        host_b in "[a-z]{3,6}",
    ) {
        prop_assume!(host_a != host_b);
        let mut store = SessionManagementStore::default();
        store.set_scope(&host_a, Some("s1"));
        let create_tok = store.begin_create(&host_a);
        let fork_tok = store.begin_fork(&host_a);
        store.set_scope(&host_b, Some("s2"));

        store.fail_create(create_tok, AppError::from_code("timeout"));
        store.fail_fork(fork_tok, AppError::from_code("timeout"));

        let snap = store.snapshot();
        prop_assert_eq!(snap.host_id, host_b);
        prop_assert_eq!(snap.create.status, MutationStatus::Idle);
        prop_assert_eq!(snap.fork.status, MutationStatus::Idle);
    }

    #[test]
    fn transcript_window_never_exceeds_its_budget(
        page_sizes in prop::collection::vec(1usize..80, 1..18),
        body_len in 0usize..6_000,
    ) {
        use crate::app_state::stores::conversation::{
            WINDOW_MAX_ITEMS, WINDOW_MAX_TEXT_BYTES,
        };

        let mut store = ConversationStore::default();
        store.open(&SessionRef::new("h1", "s1"));
        let body = "x".repeat(body_len);
        for (page, size) in page_sizes.iter().enumerate() {
            let at = i64::try_from(page + 1).unwrap_or(i64::MAX);
            let messages = (0..*size)
                .map(|index| history_message(&format!("p{page}-m{index}"), &body, at))
                .collect();
            let token = store.begin_older_history();
            store.apply_older_page(token, &HistoryPage {
                source: HistorySource::Online,
                projection: "p".into(),
                complete: false,
                messages,
                activities: Vec::new(),
                continuation: None,
            });
            let snapshot = store.snapshot();
            prop_assert!(snapshot.timeline.len() <= WINDOW_MAX_ITEMS);
            prop_assert!(
                store.timeline_text_bytes() <= WINDOW_MAX_TEXT_BYTES
                    || snapshot.timeline.len() == 1
            );
        }
    }
}
