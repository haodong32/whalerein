use super::test_support::{core, key};
use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::{OnlineStatus, PairingDecision};

#[tokio::test]
async fn wait_uses_remote_state_and_rejects_invalid_deadlines() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let passive = core
        .read_wait_state(&key("host-1", "session-1"))
        .await
        .unwrap();
    assert!(!passive.active && !passive.queue_available);
    for timeout in [0, 2_147_483_648] {
        assert!(matches!(
            core.wait_session(&key("host-1", "session-1"), timeout)
                .await,
            Err(CoreError::InvalidInput(_))
        ));
    }
    access.host.lock().unwrap().wait_timeouts = 2;
    let observation = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap();
    assert_eq!(observation.reason, crate::api::WaitReason::Idle);
    assert_eq!(access.host.lock().unwrap().wait_queries, 3);
    assert!(!observation.state.active);
    assert!(!observation.state.queue_available);
    // A live tail owns this guard; a read-only wait must not claim it.
    core.watch_active
        .store(true, std::sync::atomic::Ordering::SeqCst);
    let first_key = key("host-1", "session-1");
    let (first, second) = tokio::join!(
        core.wait_session(&first_key, 3000),
        core.wait_session(&first_key, 3000)
    );
    assert_eq!(first.unwrap().reason, crate::api::WaitReason::Idle);
    assert_eq!(second.unwrap().reason, crate::api::WaitReason::Idle);
    assert!(core.watch_active.load(std::sync::atomic::Ordering::SeqCst));
    core.watch_active
        .store(false, std::sync::atomic::Ordering::SeqCst);
    access.host.lock().unwrap().wait_timeouts = usize::MAX;
    // Leave a real timing margin: the first session lookup and coverage
    // instrumentation share the deadline, and a 100 ms budget is too tight on
    // slower native runners.
    let observation = core
        .wait_session(&key("host-1", "session-1"), 1000)
        .await
        .unwrap();
    assert_eq!(observation.reason, crate::api::WaitReason::Timeout);
    access.host.lock().unwrap().wait_timeouts = 0;
    for (code, expected) in [
        (whalerein_proto::ErrorCode::Unavailable, "unavailable"),
        (whalerein_proto::ErrorCode::Expired, "expired"),
    ] {
        access.host.lock().unwrap().query_error = Some(code);
        let failure = core
            .wait_session(&key("host-1", "session-1"), 3000)
            .await
            .unwrap_err();
        assert_eq!(failure.code(), expected);
    }
    access.host.lock().unwrap().query_error = None;
    access.host.lock().unwrap().wait_bad_id = true;
    assert!(matches!(
        core.read_wait_state(&key("host-1", "session-1")).await,
        Err(CoreError::ChannelMismatch)
    ));
    assert!(matches!(
        core.wait_session(&key("host-1", "session-1"), 3000).await,
        Err(CoreError::ChannelMismatch)
    ));
}

#[tokio::test]
async fn unknown_wait_enums_report_protocol_version_incompatible() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key = key("host-1", "session-1");
    // A newer Host may add a pending-input kind; an older Core must report an
    // upgrade problem instead of an internal failure.
    access.host.lock().unwrap().wait_pending_input = vec![99];
    let state = core.read_wait_state(&key).await.unwrap_err();
    assert_eq!(state.code(), "protocol_version_incompatible");
    assert_eq!(state.exit_code(), 9);
    assert_eq!(state.action(), "upgrade");
    let observation = core.wait_session(&key, 3000).await.unwrap_err();
    assert_eq!(observation.code(), "protocol_version_incompatible");
    // A newer Host may also add a wait reason; the same rule applies.
    access.host.lock().unwrap().wait_pending_input = Vec::new();
    access.host.lock().unwrap().wait_reason = Some(99);
    let reason = core.wait_session(&key, 3000).await.unwrap_err();
    assert_eq!(reason.code(), "protocol_version_incompatible");
    assert_eq!(reason.exit_code(), 9);
    assert_eq!(reason.action(), "upgrade");
}

#[tokio::test]
async fn lost_host_channel_does_not_revoke_device() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let old_channel = access.host.lock().unwrap().channel_id();
    access.host.lock().unwrap().drop_channel();

    let result = core.sync_session(&key("host-1", "session-1")).await;
    assert_eq!(result.unwrap(), 1);
    assert_ne!(access.host.lock().unwrap().channel_id(), old_channel);
    assert!(core.is_paired());
    assert!(!core.runtime().is_revoked());
    assert!(!secrets.is_empty());
}

// AC-03.read
#[tokio::test]
async fn a_read_retries_once_on_a_fresh_channel() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let before = access.host.lock().unwrap().query_attempts;
    access.host.lock().unwrap().replace_channel_once();
    // One logical read: the first channel is replaced, the retry negotiates a
    // fresh channel and returns the same result exactly once.
    let summary = core.get_session(&key("host-1", "session-2")).await.unwrap();
    assert_eq!(summary.session_id, "session-2");
    let host = access.host.lock().unwrap();
    assert_eq!(host.query_attempts, before + 2);
    assert_ne!(
        host.query_channels[before],
        host.query_channels[before + 1],
        "the retry must negotiate a fresh channel"
    );
    assert_eq!(host.commands_seen, 0);
}

// AC-03.read
#[tokio::test]
async fn a_persistent_read_failure_reports_the_original_error_without_retrying() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let before = access.host.lock().unwrap().query_attempts;
    access.host.lock().unwrap().query_error = Some(whalerein_proto::ErrorCode::Unavailable);
    let error = core
        .get_session(&key("host-1", "session-2"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unavailable");
    let host = access.host.lock().unwrap();
    assert_eq!(
        host.query_attempts,
        before + 1,
        "a non-channel read failure must not be resubmitted"
    );
    assert_eq!(host.commands_seen, 0);
}

#[tokio::test]
async fn a_channel_without_a_capability_rejects_the_operation_before_submission() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();

    let mut advertised = crate::pairing::default_capabilities();
    advertised
        .capabilities
        .retain(|value| *value != whalerein_proto::Capability::Messages as i32);
    access.host.lock().unwrap().channel_capabilities = Some(advertised);

    let error = core
        .send_message(&key("host-1", "session-1"), "hello")
        .await
        .expect_err("messages capability was not advertised");
    assert!(matches!(error, CoreError::Unsupported));
    assert_eq!(error.code(), "unsupported_capability");
    assert_eq!(error.exit_code(), 9);
    assert!(
        core.pending_commands().unwrap().is_empty(),
        "a gated command must not be journaled"
    );
    assert_eq!(
        access.host.lock().unwrap().commands_seen,
        0,
        "a gated command must not be submitted"
    );

    // The ordinary advertised set still carries the same operation, so the
    // gate cannot reject a normal channel.
    access.host.lock().unwrap().channel_capabilities = None;
    core.runtime().clear_channel("host-1");
    let handle = core
        .send_message(&key("host-1", "session-1"), "hello")
        .await
        .unwrap();
    assert_eq!(handle.status, OnlineStatus::Succeeded);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn host_authorization_errors_keep_pairing_without_access_confirmation() {
    for code in [
        whalerein_proto::ErrorCode::Unauthorized,
        whalerein_proto::ErrorCode::Forbidden,
    ] {
        for unavailable in [false, true] {
            let access = FakeAccess::start().await;
            let dir = tempfile::tempdir().unwrap();
            let (core, secrets) = core(dir.path());
            core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
                .await
                .unwrap();
            core.sessions("host-1").await.unwrap();
            {
                let mut host = access.host.lock().unwrap();
                host.query_error = Some(code);
                host.fail_hosts = unavailable;
            }
            let error = core.sessions("host-1").await.unwrap_err();
            assert_eq!(error.code(), crate::api::error_code_name(code));
            assert!(core.is_paired());
            assert!(!core.runtime().is_revoked());
            assert!(!secrets.is_empty());
        }
    }
}

#[tokio::test]
async fn completes_pairing_session_control_diagnostics_and_revocation_workflow() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());

    let outcome = core
        .pair(&access.pairing_uri(), |prompt| {
            assert_eq!(prompt.host_id, "host-1");
            assert_eq!(prompt.fingerprint.len(), 64);
            PairingDecision::approve()
        })
        .await
        .unwrap();
    assert_eq!(outcome.host_id, "host-1");
    assert_eq!(outcome.access_url, access.url().as_str());
    assert!(core.is_paired());
    assert!(!secrets.is_empty());

    // Private key and token never enter configuration.
    let config = std::fs::read_to_string(dir.path().join("config.json")).unwrap();
    assert!(!config.contains("device-token"));
    assert!(!config.contains("private"));
    assert!(config.contains(&outcome.device_id));

    let hosts = core.hosts().await.unwrap();
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].host_id, "host-1");

    let sessions = core.sessions("host-1").await.unwrap();
    assert_eq!(sessions.source, "remote");
    assert!(sessions.complete);
    assert_eq!(sessions.sessions[0].session_id, "session-1");
    assert_eq!(sessions.sessions[0].title, "test session");

    // The device connection is opened on demand and app-owned; this flow only
    // proves the secure channel exists. A dedicated case covers the connection
    // state machine.
    let channel = access.host.lock().unwrap().channel_id();
    assert!(channel.is_some());

    let handle = core
        .send_message(&key("host-1", "session-1"), "hello")
        .await
        .unwrap();
    assert_eq!(handle.status, OnlineStatus::Succeeded);
    assert_eq!(handle.message_id.as_deref(), Some("message-1"));
    assert_eq!(handle.delivery_id.as_deref(), Some("delivery-1"));
    assert!(!handle.request_id.is_empty());
    assert!(!handle.command_id.is_empty());
    assert_eq!(
        access.host.lock().unwrap().last_delivery_mode,
        Some(whalerein_proto::DeliveryMode::EnqueueAfterRun as i32)
    );
    core.send_message_with_delivery(
        &key("host-1", "session-1"),
        "fixture",
        crate::api::DeliveryMode::Steer,
    )
    .await
    .unwrap();
    assert_eq!(
        access.host.lock().unwrap().last_delivery_mode,
        Some(whalerein_proto::DeliveryMode::Steer as i32)
    );

    let session = core.get_session(&key("host-1", "session-1")).await.unwrap();
    assert_eq!(session.title, "test session");

    let live = crate::api::test_support::live_approval(
        "approval-1",
        "session-1",
        whalerein_proto::ApprovalState::Pending,
        3,
        9,
    );
    let digest = live.digest.clone();
    access.host.lock().unwrap().approvals = vec![live];
    let approval = core
        .approve("host-1", "approval-1", &digest, 3)
        .await
        .unwrap();
    assert_eq!(approval.status, OnlineStatus::Succeeded);

    let report = core.doctor().unwrap();
    assert_eq!(report.address.as_deref(), Some(access.url().as_str()));
    assert_eq!(report.commands.non_terminal, 0);
    assert_eq!(report.commands.unknown, 0);
    let json = serde_json::to_string(&report).unwrap();
    assert!(!json.contains("session-1"));
    assert!(!json.contains("host-1"));

    let manifest = core
        .export_diagnostics(&dir.path().join("diagnostic.json"))
        .unwrap();
    assert!(manifest.bytes > 0);
    let bundle = std::fs::read_to_string(dir.path().join("diagnostic.json")).unwrap();
    assert!(bundle.contains("redactions"));
    assert!(!bundle.contains("hello"));
    assert!(!bundle.contains("session-1"));

    let revoked = core.revoke().await.unwrap();
    assert_eq!(revoked.device_id, outcome.device_id);
    assert!(access.host.lock().unwrap().revoked);
    assert!(!core.is_paired());
    assert!(!secrets.is_empty());
    assert!(!dir.path().join("config.json").exists());
    // Windows can keep the (now key-less) SQLite file open until process exit;
    // authorization is already gone, so only assert the portable invariant.
    #[cfg(not(windows))]
    assert!(!dir.path().join("cache.sqlite3").exists());
    assert!(matches!(core.hosts().await, Err(CoreError::NotPaired)));
}

#[tokio::test]
async fn pairing_rejection_does_not_finish_or_store_material() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let error = core
        .pair(&access.pairing_uri(), |_| PairingDecision::reject())
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::PairingCancelled));
    assert!(!core.is_paired());
    assert!(!secrets.is_empty());
    assert!(!dir.path().join("config.json").exists());
}

#[tokio::test]
async fn fingerprint_mismatch_does_not_finish() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let error = core
        .pair(&access.pairing_uri(), |_| {
            PairingDecision::expect("00".repeat(32))
        })
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::FingerprintMismatch { .. }));
    assert!(!core.is_paired());
    assert!(!secrets.is_empty());
}

#[tokio::test]
async fn host_offline_is_reported_without_fabricating_success() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().host_online = false;
    let error = core.sessions("host-1").await.unwrap_err();
    assert!(matches!(error, CoreError::HostOffline));
    assert_eq!(error.exit_code(), 5);
}

#[tokio::test]
async fn pairing_on_a_different_access_origin_is_a_server_mismatch() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // The origin of the server this instance is bound to, for the assertion
    // below. The invitation names the same value percent-encoded.
    let bound_origin = crate::api::config::access_origin(
        url::Url::parse(&access.pairing_uri())
            .unwrap()
            .query_pairs()
            .find(|(key, _)| key == "access")
            .map(|(_, value)| value.into_owned())
            .unwrap()
            .as_str(),
    )
    .unwrap()
    .to_string();
    let other_access = FakeAccess::start().await;
    let error = core
        .pair(&other_access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap_err();
    // A second self-hosted server is named explicitly so the shell can prompt
    // for a reset instead of presenting an ambiguous conflict.
    match &error {
        CoreError::ServerMismatch {
            bound_origin: reported,
        } => assert_eq!(reported, &bound_origin),
        other => panic!("unexpected classification: {other:?}"),
    }
    assert_eq!(error.code(), "server_mismatch");
    assert_eq!(error.exit_code(), 4);
}

#[tokio::test]
async fn unpaired_snapshot_calls_fail_closed() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert!(matches!(core.hosts().await, Err(CoreError::NotPaired)));
    assert!(matches!(
        core.sessions("host-1").await,
        Err(CoreError::NotPaired)
    ));
    assert!(matches!(
        core.send_message(&key("host-1", "session-1"), "hello")
            .await,
        Err(CoreError::NotPaired)
    ));
}

#[tokio::test]
async fn explicit_sync_delivers_typed_committed_messages() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert_eq!(
        core.sync_session(&key("host-1", "session-1"))
            .await
            .unwrap(),
        1
    );
    let key = core.session_key("session-1").await.unwrap();
    assert_eq!(core.cached_messages(&key).unwrap().len(), 1);
}

#[tokio::test]
async fn model_selection_uses_fresh_capability_and_preserves_receipt() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = 1;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    assert_eq!(
        core.list_models("host-1")
            .await
            .unwrap()
            .default_selection
            .unwrap()
            .model,
        "model"
    );
    assert!(core
        .read_session_model(&key("host-1", "session-1"))
        .await
        .unwrap()
        .pending
        .is_none());
    access.host.lock().unwrap().model_selection_available = false;
    assert!(matches!(
        core.list_models("host-1").await,
        Err(CoreError::Unsupported)
    ));
    assert!(matches!(
        core.read_session_model(&key("host-1", "session-1")).await,
        Err(CoreError::Unsupported)
    ));
    assert!(matches!(
        core.select_session_model(&key("host-1", "session-1"), "provider", "model", None)
            .await,
        Err(CoreError::Unsupported)
    ));
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    access.host.lock().unwrap().model_selection_available = true;
    let receipt = core
        .select_session_model(
            &key("host-1", "session-1"),
            "provider",
            "model",
            Some("high"),
        )
        .await
        .unwrap()
        .model_selection
        .unwrap();
    assert_eq!(receipt.selected.unwrap().effort.as_deref(), Some("high"));
    assert_eq!(receipt.default_persistence, "unconfirmed");
    assert_eq!(receipt.effect_scope, "session_and_source_default_attempt");
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    access.host.lock().unwrap().query_error = Some(whalerein_proto::ErrorCode::InvalidArgument);
    assert!(matches!(
        core.host_capabilities("host-1").await,
        Err(CoreError::ProtocolIncompatible)
    ));
    access.host.lock().unwrap().query_error = Some(whalerein_proto::ErrorCode::Unauthorized);
    assert!(core.host_capabilities("host-1").await.is_err());
}

#[tokio::test]
async fn question_queries_are_scoped_and_guarded_answers_keep_the_receipt() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let page = core
        .list_questions(&key("host-1", "session-1"), "")
        .await
        .unwrap();
    assert!(core
        .cancel_question_answer(&key("host-1", "session-1"), "command-1")
        .await
        .unwrap());
    assert_eq!(
        core.cancel_question_answer(&key("host-1", "session-1"), "")
            .await
            .unwrap_err()
            .code(),
        "invalid_argument"
    );
    assert_eq!(page.batches.len(), 1);
    let batch = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    assert_eq!(
        batch.questions[0].options[0].description.as_deref(),
        Some("Option")
    );
    assert_eq!(
        core.get_question(&key("host-1", "session-1"), "other")
            .await
            .unwrap_err()
            .code(),
        "not_found"
    );
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    // A batch that belongs to another session must be rejected before any
    // command is journaled or submitted.
    let before_commands = access.host.lock().unwrap().commands_seen;
    let mismatch = key("host-1", "session-2");
    assert!(matches!(
        core.answer_question_with_id(&mismatch, &batch, vec![answer.clone()], None)
            .await,
        Err(CoreError::Conflict(_))
    ));
    assert_eq!(access.host.lock().unwrap().commands_seen, before_commands);
    let handle = core
        .answer_question(&key("host-1", "session-1"), &batch, vec![answer.clone()])
        .await
        .unwrap();
    assert_eq!(
        handle.question_receipt.unwrap().phase,
        "QUESTION_REPLY_QUEUED"
    );
    let mut invalid = batch.clone();
    invalid.content_unavailable = true;
    let before_commands = access.host.lock().unwrap().commands_seen;
    let unavailable = core
        .answer_question(&key("host-1", "session-1"), &invalid, vec![answer.clone()])
        .await
        .unwrap_err();
    assert_eq!(unavailable.code(), "payload_too_large");
    assert_eq!(access.host.lock().unwrap().commands_seen, before_commands);
    invalid = batch.clone();
    invalid.source_epoch.clear();
    assert_eq!(
        core.answer_question(&key("host-1", "session-1"), &invalid, vec![answer.clone()])
            .await
            .unwrap_err()
            .code(),
        "invalid_argument"
    );
    invalid = batch.clone();
    invalid.phase = "QUESTION_SETTLED".into();
    assert_eq!(
        core.answer_question(&key("host-1", "session-1"), &invalid, vec![answer])
            .await
            .unwrap_err()
            .code(),
        "invalid_argument"
    );
}

#[tokio::test]
async fn wait_reconnects_with_a_fresh_channel_without_revoking_pairing() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let old = access.host.lock().unwrap().channel_id();
    access.host.lock().unwrap().drop_channel();
    let result = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap();
    assert_eq!(result.reason, crate::api::WaitReason::Idle);
    assert_ne!(access.host.lock().unwrap().channel_id(), old);
    assert!(core.is_paired());
    assert!(!secrets.is_empty());
}

#[tokio::test]
async fn wait_recovery_reissues_a_new_identity_with_only_remaining_budget() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.wait_drop_channel_once = true;
        host.wait_receipt_delay_ms = 150;
    }
    let result = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap();
    assert_eq!(result.reason, crate::api::WaitReason::Idle);
    let host = access.host.lock().unwrap();
    assert_eq!(host.wait_ids.len(), 2);
    assert_ne!(host.wait_ids[0], host.wait_ids[1]);
    assert!(host.wait_timeout_values[1] + 50 < host.wait_timeout_values[0]);
}

#[tokio::test]
async fn wait_deadline_during_delayed_first_result_is_an_error() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_receipt_delay_ms = 250;
    let started = tokio::time::Instant::now();
    assert!(matches!(
        core.wait_session(&key("host-1", "session-1"), 100).await,
        Err(CoreError::Timeout)
    ));
    // The contract is the Timeout, not the scheduler latency: only a stuck
    // implementation would exceed this bound, which coverage instrumentation
    // and slower Windows timers can otherwise trip.
    assert!(started.elapsed() < Duration::from_secs(10));
}

#[tokio::test]
async fn wait_slice_budget_is_calculated_after_a_delayed_channel_handshake() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().channel_receipt_delay_ms = 200;
    assert_eq!(
        core.wait_session(&key("host-1", "session-1"), 1500)
            .await
            .unwrap()
            .reason,
        crate::api::WaitReason::Idle
    );
    let host = access.host.lock().unwrap();
    assert!(
        host.wait_last_timeout_ms <= 1100,
        "slice did not account for handshake time"
    );
}

#[tokio::test]
async fn cancelling_a_wait_attempts_to_cancel_its_exact_remote_observation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_receipt_delay_ms = 1000;
    let runner =
        tokio::spawn(async move { core.wait_session(&key("host-1", "session-1"), 3000).await });
    tokio::time::timeout(Duration::from_secs(1), async {
        while access.host.lock().unwrap().wait_ids.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    runner.abort();
    let _ = runner.await;
    tokio::time::timeout(Duration::from_secs(1), async {
        while access.host.lock().unwrap().wait_cancel_ids.is_empty() {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    let host = access.host.lock().unwrap();
    assert_eq!(host.wait_cancel_ids, host.wait_ids);
    assert_eq!(host.commands_seen, 0);
}

#[tokio::test]
async fn creation_requires_live_supported_host_without_submitting_a_mutation() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = 1;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    for code in [
        whalerein_proto::ErrorCode::UnsupportedCapability,
        whalerein_proto::ErrorCode::InvalidArgument,
    ] {
        access.host.lock().unwrap().query_error = Some(code);
        assert!(matches!(
            core.create_session("host-1", CreateSessionInput::default())
                .await,
            Err(CoreError::ProtocolIncompatible)
        ));
        assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    }
    {
        let mut host = access.host.lock().unwrap();
        host.query_error = None;
        host.host_online = false;
    }
    assert!(matches!(
        core.create_session("host-1", CreateSessionInput::default())
            .await,
        Err(CoreError::HostOffline)
    ));
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    assert!(core.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn model_operations_do_not_cache_or_defer_when_host_is_offline() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = 1;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    assert!(core.list_models("host-1").await.is_ok());
    assert!(core
        .read_session_model(&key("host-1", "session-1"))
        .await
        .is_ok());
    access.host.lock().unwrap().host_online = false;
    assert!(core.list_models("host-1").await.is_err());
    assert!(core
        .read_session_model(&key("host-1", "session-1"))
        .await
        .is_err());
    assert!(core
        .select_session_model(&key("host-1", "session-1"), "provider", "model", None)
        .await
        .is_err());
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    access.host.lock().unwrap().host_online = true;
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
}

#[tokio::test]
async fn concurrent_waits_on_distinct_sessions_share_initial_channel() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let first_key = key("host-1", "session-1");
    let second_key = key("host-1", "session-2");
    let (first, second) = tokio::join!(
        core.wait_session(&first_key, 3000),
        core.wait_session(&second_key, 3000)
    );
    assert_eq!(first.unwrap().session_id, "session-1");
    assert_eq!(second.unwrap().session_id, "session-2");
}

#[tokio::test]
async fn concurrent_waits_recover_one_replaced_channel_without_evicting_each_other() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let baseline;
    {
        let mut host = access.host.lock().unwrap();
        baseline = host.channel_handshake_steps;
        host.wait_drop_channel_once = true;
        host.wait_receipt_delay_ms = 150;
    }
    let first_key = key("host-1", "session-1");
    let second_key = key("host-1", "session-2");
    let (first, second) = tokio::join!(
        core.wait_session(&first_key, 3000),
        core.wait_session(&second_key, 3000)
    );
    assert_eq!(first.unwrap().session_id, "session-1");
    assert_eq!(second.unwrap().session_id, "session-2");
    assert!(core.is_paired());
    // Each waiter may recover the replaced channel independently before the
    // shared channel is installed; every recovered handshake is still bounded.
    let steps = access.host.lock().unwrap().channel_handshake_steps;
    assert!(
        steps >= baseline + 2 && steps <= baseline + 4,
        "unexpected recovery handshakes: {steps} (baseline {baseline})"
    );
}

#[tokio::test]
async fn revocation_during_channel_handshake_cannot_restore_a_channel() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().channel_receipt_delay_ms = 200;
    let running = core.clone();
    let task = tokio::spawn(async move {
        running
            .wait_session(&key("host-1", "session-1"), 3000)
            .await
    });
    tokio::time::timeout(Duration::from_secs(1), async {
        while access.host.lock().unwrap().channel_handshake_steps == 0 {
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .unwrap();
    core.runtime().revoke();
    assert!(matches!(task.await.unwrap(), Err(CoreError::Revoked)));
    assert!(core.runtime().channel("host-1").is_none());
    assert_eq!(
        core.runtime().handshake_phase("host-1"),
        crate::runtime::HandshakePhase::Failed
    );
}

#[tokio::test(flavor = "multi_thread", worker_threads = 4)]
async fn concurrent_cold_waits_share_identity_initialization() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (paired, secrets) = core(dir.path());
    paired
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let core = Core::new(CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets,
    })
    .unwrap();
    let barrier = std::sync::Arc::new(tokio::sync::Barrier::new(9));
    let mut tasks = Vec::new();
    for i in 0..8 {
        let core = core.clone();
        let barrier = barrier.clone();
        tasks.push(tokio::spawn(async move {
            barrier.wait().await;
            core.wait_session(&key("host-1", &format!("session-{i}")), 5000)
                .await
        }));
    }
    barrier.wait().await;
    for task in tasks {
        task.await.unwrap().unwrap();
    }
}

#[tokio::test]
async fn wait_recovers_only_the_explicit_channel_replacement_signal() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_replaced_once = true;
    access.host.lock().unwrap().wait_extra_replacements = 1;
    let result = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap();
    assert_eq!(result.reason, crate::api::WaitReason::Idle);
    let host = access.host.lock().unwrap();
    assert_eq!(host.wait_ids.len(), 3);
    assert_ne!(host.wait_ids[0], host.wait_ids[1]);
    assert_ne!(host.wait_ids[1], host.wait_ids[2]);
}

#[tokio::test]
async fn wait_recovers_transport_unavailability_after_a_valid_slice() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.wait_timeouts = 1;
        host.wait_unavailable_at = 2;
    }
    let result = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap();
    assert_eq!(result.reason, crate::api::WaitReason::Idle);
    assert_eq!(access.host.lock().unwrap().wait_queries, 3);
}

#[tokio::test]
async fn wait_preserves_a_source_authorization_error_without_retrying_it() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_source_unauthorized_once = true;
    let error = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unauthorized");
    assert_eq!(access.host.lock().unwrap().wait_queries, 1);
    assert!(core.is_paired());
}

#[tokio::test]
async fn wait_reports_persistent_transport_failure_during_recovery_handshake() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.wait_timeouts = 1;
        host.wait_replace_at = 2;
        host.fail_handshake_polls_after_replacement = true;
    }
    let started = tokio::time::Instant::now();
    let error = core
        .wait_session(&key("host-1", "session-1"), 1500)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CoreError::Timeout | CoreError::Unavailable(_)
    ));
    assert!(started.elapsed() < Duration::from_secs(2));
    assert!(access.host.lock().unwrap().wait_queries >= 1);
    assert!(core.is_paired());
}

#[tokio::test]
async fn wait_rejects_tampered_error_body_even_if_status_claims_channel_replaced() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_corrupt_source_error_once = true;
    let error = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap_err();
    assert!(matches!(
        error,
        CoreError::Security(_) | CoreError::Internal(_)
    ));
    assert_eq!(access.host.lock().unwrap().wait_queries, 1);
    assert!(core.is_paired());
    assert!(!core.runtime().is_revoked());
    assert!(!secrets.is_empty());
}

#[tokio::test]
async fn authenticated_source_error_takes_precedence_over_a_conflicting_status_code() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access
        .host
        .lock()
        .unwrap()
        .wait_conflicting_source_error_once = true;
    let error = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unauthorized");
    assert_eq!(error.source_layer(), "source");
    assert_eq!(access.host.lock().unwrap().wait_queries, 1);
    assert!(core.is_paired() && !core.runtime().is_revoked() && !secrets.is_empty());
}

#[tokio::test]
async fn authenticated_source_error_takes_precedence_over_a_conflicting_success_status() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_forged_success_once = true;
    let error = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unauthorized");
    assert_eq!(error.source_layer(), "source");
    assert_eq!(access.host.lock().unwrap().wait_queries, 1);
    assert!(core.is_paired() && !core.runtime().is_revoked() && !secrets.is_empty());
}

#[tokio::test]
async fn wait_rejects_a_foreign_channel_error_body_without_retrying() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().wait_foreign_frame_once = true;
    let error = core
        .wait_session(&key("host-1", "session-1"), 3000)
        .await
        .unwrap_err();
    assert!(matches!(error, CoreError::Security(_)));
    assert_eq!(access.host.lock().unwrap().wait_queries, 1);
    assert!(core.is_paired() && !core.runtime().is_revoked() && !secrets.is_empty());
}

#[tokio::test]
async fn rejected_agent_creation_capability_query_preserves_session_controls() {
    let access = FakeAccess::start().await;
    access.host.lock().unwrap().routing_version = 1;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    for code in [
        whalerein_proto::ErrorCode::InvalidArgument,
        whalerein_proto::ErrorCode::UnsupportedCapability,
    ] {
        access.host.lock().unwrap().legacy_capabilities_error = Some(code);
        let before = access.host.lock().unwrap().commands_seen;
        let error = core
            .create_session("host-1", CreateSessionInput::default())
            .await
            .unwrap_err();
        assert_eq!(error.code(), code.as_str_name());
        assert_eq!(access.host.lock().unwrap().commands_seen, before);
        assert_eq!(
            core.sessions("host-1").await.unwrap().sessions[0].session_id,
            "session-1"
        );
        assert_eq!(
            core.send_message(&key("host-1", "session-1"), "fixture")
                .await
                .unwrap()
                .status,
            OnlineStatus::Succeeded
        );
        assert_eq!(
            core.interrupt(&key("host-1", "session-1"))
                .await
                .unwrap()
                .status,
            OnlineStatus::Succeeded
        );
    }
}

#[tokio::test]
async fn explicit_resolution_keeps_host_discovery_out_of_the_wait_deadline() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // Resolution may be slow; the wait budget starts only after it returns.
    access.host.lock().unwrap().hosts_delay_ms = 500;
    let resolved = core.session_key("session-1").await.unwrap();
    let hosts_after_resolution = access.host.lock().unwrap().hosts_queries;
    assert!(
        hosts_after_resolution > 0,
        "resolution must read the Host directory"
    );
    // Make a late re-discovery or handshake receipt take far longer than the
    // wait budget, while the correct path (a 60 ms own timer) stays fast even
    // under heavy machine load. The dispatch count below proves structurally
    // that no second discovery ran.
    access.host.lock().unwrap().hosts_delay_ms = 10_000;
    access.host.lock().unwrap().channel_receipt_delay_ms = 10_000;
    let started = std::time::Instant::now();
    assert!(matches!(
        core.wait_session(&resolved, 60).await,
        Err(CoreError::Timeout)
    ));
    let elapsed = started.elapsed();
    assert!(
        elapsed < Duration::from_secs(3),
        "wait_session must enforce its own 60 ms timeout without charging a slow \
         discovery (10 s) or handshake receipt (10 s), took {elapsed:?}"
    );
    assert_eq!(
        access.host.lock().unwrap().hosts_queries,
        hosts_after_resolution,
        "wait_session must not repeat host discovery"
    );
    assert_eq!(access.host.lock().unwrap().wait_queries, 0);
    // A total deadline that also covers resolution is a CLI-layer concern; Core
    // promises only that a resolved key is not charged a second discovery.
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_does_not_hide_confirmed_revocation_from_cache_admission() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    revoked_commands::write_marker(dir.path(), "confirmed-saved").unwrap();
    assert!(matches!(core.hosts().await, Err(CoreError::Revoked)));
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_preserves_revocation_retention_loss() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    revoked_commands::write_marker(dir.path(), "confirmed-lost").unwrap();
    assert!(matches!(
        core.hosts().await,
        Err(CoreError::RevokedRetentionUnverified)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_rejects_malformed_revocation_marker() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    std::fs::write(dir.path().join("admission-revoked"), b"malformed").unwrap();
    assert!(matches!(core.hosts().await, Err(CoreError::Internal(_))));
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_tolerates_unrelated_cache_failure() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let pairing = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    *core.cache.lock().unwrap() = None;
    secrets
        .save(&keys::cache_key(&pairing.device_id), &[0])
        .unwrap();
    assert_eq!(core.hosts().await.unwrap().len(), 1);
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_reports_retention_unverified_while_revocation_is_waiting() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    revoked_commands::write_marker(dir.path(), "confirmed-waiting").unwrap();
    assert!(core.revoked_identity_retention_unverified().unwrap());
    assert!(matches!(
        core.hosts().await,
        Err(CoreError::RevokedRetentionUnverified)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn host_discovery_treats_unverifiable_warning_symlink_as_unverified() {
    use std::os::unix::fs::symlink;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    revoked_commands::write_marker(dir.path(), "confirmed-saved").unwrap();
    symlink("missing", dir.path().join("revocation-retention-warning")).unwrap();
    assert!(core.revoked_identity_retention_unverified().unwrap());
    assert!(matches!(
        core.hosts().await,
        Err(CoreError::RevokedRetentionUnverified)
    ));
}

#[cfg(unix)]
#[tokio::test]
async fn active_pairing_rejects_forget_even_if_admission_is_temporarily_shared() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_shared_waiting(dir.path()).unwrap();
    assert!(matches!(core.forget_device(), Err(CoreError::Conflict(_))));
    assert!(matches!(
        core.forget_local_device(),
        Err(CoreError::Unavailable(_))
    ));
    assert!(core.is_paired());
    assert!(secrets
        .load(&keys::device_token(&paired.device_id))
        .unwrap()
        .is_some());
    drop(guard);
    assert!(matches!(core.forget_device(), Err(CoreError::Conflict(_))));
    core.forget_local_device().unwrap();
    assert!(!core.is_paired());
}

#[tokio::test]
async fn select_session_model_submits_directly_without_preflight_read() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // Selecting submits a single command directly instead of paying pre-flight
    // GetSession / ReadSessionModel round trips.
    let before = access.host.lock().unwrap().commands_seen;
    let handle = core
        .select_session_model(&key("host-1", "session-1"), "provider", "model", None)
        .await
        .unwrap();
    assert_eq!(handle.status, OnlineStatus::Succeeded);
    let receipt = handle.model_selection.expect("model receipt");
    let selected = receipt.selected.expect("selected model");
    assert_eq!(selected.provider, "provider");
    assert_eq!(selected.model, "model");
    assert_eq!(selected.effort, None);
    assert_eq!(receipt.effect_scope, "session_and_source_default_attempt");
    assert_eq!(receipt.default_persistence, "unconfirmed");
    assert_eq!(access.host.lock().unwrap().commands_seen, before + 1);

    let high = core
        .select_session_model(
            &key("host-1", "session-1"),
            "provider",
            "model",
            Some("high"),
        )
        .await
        .unwrap();
    assert_eq!(high.status, OnlineStatus::Succeeded);
    assert_eq!(
        high.model_selection.unwrap().selected.unwrap().effort,
        Some("high".into())
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, before + 2);
}

#[test]
fn outbound_envelope_takes_the_minimum_of_local_and_peer_overrides() {
    use crate::access::transport::{TransportBudget, TransportProfile, TransportSettings};

    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let local = TransportBudget::resolve(&TransportSettings {
        profile: TransportProfile::Roomy,
        overrides: None,
    })
    .unwrap();
    core.runtime.set_transport_budget(local);
    assert_eq!(core.outbound_envelope_bytes("host-1"), local.envelope_bytes);

    // A relation-valid smaller peer override lowers the outbound limit.
    let mut smaller = local;
    smaller.envelope_bytes = 8 * 1024 * 1024;
    core.runtime.set_channel_receive("host-1", smaller, 3);
    assert_eq!(
        core.outbound_envelope_bytes("host-1"),
        smaller.envelope_bytes
    );

    // A larger peer advertisement cannot raise the local limit.
    let mut larger = local;
    larger.envelope_bytes = 64 * 1024 * 1024;
    core.runtime.set_channel_receive("host-1", larger, 4);
    assert_eq!(core.outbound_envelope_bytes("host-1"), local.envelope_bytes);
}

#[tokio::test]
async fn epoch5_query_lane_uses_the_shared_ws_connection() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let sessions = core.list_sessions("host-1").await.unwrap();
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(
        core.connection_snapshot("host-1")
            .map(|snapshot| snapshot.state),
        Some(crate::runtime::ConnectionState::Connected),
        "the query ran on the shared Host connection"
    );
}

#[tokio::test]
async fn a_standalone_channel_sends_an_empty_msg3_and_stages_no_authority() {
    // Standalone device tokens carry no App session: message 1 must leave
    // `scoped_authority` empty, message 3 must stay empty, and nothing may be
    // relayed or POSTed as a proof. The Host accepts the empty finish only in
    // this case.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    core.list_sessions("host-1").await.unwrap();

    let host = access.host.lock().unwrap();
    assert!(
        host.last_hello_scoped_authority.is_empty(),
        "a standalone hello must not carry an authority"
    );
    assert!(
        host.last_session_proof.is_none(),
        "a standalone channel sends the empty message-3 payload"
    );
    assert_eq!(host.authority_relay_calls, 0);
    assert_eq!(host.session_proof_posts, 0);
}

#[tokio::test]
async fn an_unpaired_host_observation_has_no_snapshot_and_keeps_the_probe_code() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let (snapshot, code) = core.observe_host_connection("host-1").await;
    assert!(
        snapshot.is_none(),
        "a failed probe must not fabricate a connection state"
    );
    assert_eq!(code, Some("not_paired"));
}

#[tokio::test]
async fn a_paired_host_observation_returns_the_live_snapshot_without_a_probe_error() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let (snapshot, code) = core.observe_host_connection("host-1").await;
    assert_eq!(code, None);
    assert_eq!(
        snapshot.map(|snapshot| snapshot.state),
        Some(crate::runtime::ConnectionState::Connected)
    );
}

#[tokio::test]
async fn warm_ws_queries_reuse_cached_channel_without_reentering_handshake() {
    use crate::api::{DiagnosticEvent, DiagnosticSink};
    use crate::diagnostics::journal::{DiagnosticKind, Diagnostics};
    use std::sync::atomic::{AtomicUsize, Ordering};

    struct HandshakeCounter(AtomicUsize);
    impl DiagnosticSink for HandshakeCounter {
        fn on_event(&self, event: &DiagnosticEvent) {
            if matches!(
                event.kind,
                DiagnosticKind::OperationStage {
                    stage: "handshake",
                    outcome: "started",
                    ..
                }
            ) {
                self.0.fetch_add(1, Ordering::SeqCst);
            }
        }
    }

    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let counter = Arc::new(HandshakeCounter(AtomicUsize::new(0)));
    let (mut core, _) = core(dir.path());
    core.diagnostics = Arc::new(Diagnostics::new(Some(counter.clone())));
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();

    // First query establishes the shared WebSocket transport and Noise channel.
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    let after_first = counter.0.load(Ordering::SeqCst);
    assert!(after_first >= 1, "expected initial handshake");

    // Subsequent queries on the warm channel must reuse it directly with zero
    // additional handshake stages.
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    assert_eq!(
        counter.0.load(Ordering::SeqCst),
        after_first,
        "warm queries must not re-enter ensure_channel handshake path"
    );
}

#[tokio::test]
async fn a_cleared_channel_forces_a_fresh_handshake_on_the_next_query() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    let connection = core
        .connections
        .running("host-1")
        .expect("the warm query keeps a running Host connection");
    let first_channel = core
        .runtime
        .channel("host-1")
        .expect("the first query establishes a channel")
        .channel_id()
        .to_owned();
    let steps_before = access.host.lock().unwrap().channel_handshake_steps;

    // Hub presence offline clears the Runtime channel. The next query must
    // handshake again instead of reusing keys the Hub no longer holds.
    core.runtime.clear_channel("host-1");
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    let steps_after = access.host.lock().unwrap().channel_handshake_steps;
    assert!(
        steps_after > steps_before,
        "first query after channel invalidation must perform a fresh handshake ({steps_before} -> {steps_after})"
    );
    let next_channel = core
        .runtime
        .channel("host-1")
        .expect("the fresh handshake installs a channel")
        .channel_id()
        .to_owned();
    assert_ne!(
        next_channel, first_channel,
        "the stale cached channel must not be reused after invalidation"
    );
    assert!(connection.is_running(), "the transport stayed up");
}

#[test]
fn the_node_probe_gate_is_single_flight_and_per_instance() {
    let first = NodeProbeState::new();
    let second = NodeProbeState::new();

    let held = first
        .begin(false)
        .expect("the first probe acquires the gate");
    assert!(
        first.begin(false).is_none(),
        "a concurrent probe for the same profile must not start"
    );
    assert!(
        first.begin(true).is_none(),
        "a forced probe still shares the single-flight gate"
    );
    // A different profile has its own window.
    assert!(second.begin(false).is_some());

    held.mark_reported();
    drop(held);
    assert!(
        first.begin(false).is_none(),
        "a completed probe inside the cooldown must not run again"
    );
    assert!(
        first.begin(true).is_some(),
        "an explicit force bypasses the cooldown but not single-flight"
    );

    first.reset();
    assert!(
        first.begin(false).is_some(),
        "logout resets the cooldown for the next account"
    );
}

#[tokio::test]
async fn an_unexpected_query_payload_is_a_protocol_version_error() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key = key("host-1", "session-1");
    // A newer Host answers a query with another response variant.
    access.host.lock().unwrap().wrong_payload = true;
    let mut cases: Vec<(&str, CoreError)> = Vec::new();
    cases.push((
        "sessions_page",
        core.sessions_page(&SessionListRequest::first_page("host-1"))
            .await
            .unwrap_err(),
    ));
    cases.push((
        "session_details",
        core.session_details(&key).await.unwrap_err(),
    ));
    cases.push((
        "list_sources",
        core.list_sources("host-1").await.unwrap_err(),
    ));
    cases.push((
        "runtime_snapshot",
        core.runtime_snapshot("host-1").await.unwrap_err(),
    ));
    cases.push(("pending_queue", core.pending_queue(&key).await.unwrap_err()));
    cases.push((
        "get_approval",
        core.get_approval("host-1", "approval-1").await.unwrap_err(),
    ));
    cases.push((
        "list_approvals",
        core.list_approvals("host-1", "session-1")
            .await
            .unwrap_err(),
    ));
    cases.push((
        "list_questions",
        core.list_questions(&key, "").await.unwrap_err(),
    ));
    cases.push((
        "get_question",
        core.get_question(&key, "batch-1").await.unwrap_err(),
    ));
    cases.push((
        "cancel_question_answer",
        core.cancel_question_answer(&key, "command-1")
            .await
            .unwrap_err(),
    ));
    for (name, error) in cases {
        assert_eq!(
            error.code(),
            "protocol_version_incompatible",
            "{name}: {error}"
        );
        assert_eq!(error.exit_code(), 9, "{name}: {error}");
        assert_eq!(error.action(), "upgrade", "{name}: {error}");
    }
}

#[tokio::test]
async fn scope_echo_mismatches_are_security_errors() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key = key("host-1", "session-1");

    // A question list or single read that names another session is a scope
    // failure, not an internal error.
    access.host.lock().unwrap().question_session_override = Some("session-2".into());
    let listed = core.list_questions(&key, "").await.unwrap_err();
    assert_eq!(listed.code(), "security_error", "{listed}");
    let fetched = core.get_question(&key, "batch-1").await.unwrap_err();
    assert_eq!(fetched.code(), "security_error", "{fetched}");
    access.host.lock().unwrap().question_session_override = None;

    // A batch identity that differs from the requested one is also a scope
    // failure.
    access.host.lock().unwrap().question_batch_override = Some("batch-2".into());
    let fetched = core.get_question(&key, "batch-1").await.unwrap_err();
    assert_eq!(fetched.code(), "security_error", "{fetched}");
    access.host.lock().unwrap().question_batch_override = None;

    // An approval reply whose identity differs from the requested approval is
    // rejected rather than reported as an internal failure.
    access.host.lock().unwrap().approvals = vec![whalerein_proto::Approval {
        approval_id: "approval-1".into(),
        session_id: "session-1".into(),
        state: whalerein_proto::ApprovalState::Pending as i32,
        version: 1,
        ..Default::default()
    }];
    access.host.lock().unwrap().approval_id_override = Some("approval-2".into());
    let identity = core.get_approval("host-1", "approval-1").await.unwrap_err();
    assert_eq!(identity.code(), "security_error", "{identity}");
    access.host.lock().unwrap().approval_id_override = None;
}

#[tokio::test]
async fn a_newer_lifecycle_disposition_is_a_protocol_version_error() {
    // A newer lifecycle disposition on a create receipt must surface the
    // upgrade contract instead of a retryable unknown result.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.routing_version = 1;
        host.session_create_supported = true;
        host.lifecycle_disposition_override = Some(99);
    }
    let error = core
        .create_session("host-1", CreateSessionInput::default())
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn a_newer_question_receipt_phase_is_a_protocol_version_error() {
    // A newer question-receipt phase must not be silently dropped and turned
    // into a retryable unknown answer result.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let key = key("host-1", "session-1");
    let batch = core.get_question(&key, "batch-1").await.unwrap();
    access.host.lock().unwrap().question_receipt_phase_override = Some(99);
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let error = core
        .answer_question(&key, &batch, vec![answer])
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn a_newer_command_result_status_is_a_protocol_version_error() {
    // A newer durable command-result status must not fold into the known
    // retryable `unknown` status.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().settled_command_status_raw = Some(99);
    let error = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn a_newer_command_result_error_code_is_a_protocol_version_error() {
    // A newer durable command-result error code must not degrade to
    // `internal` or lose the code.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.settled_command_status = whalerein_proto::OnlineStatus::Failed;
        host.settled_error_code_raw = Some(99);
    }
    let error = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn a_newer_query_result_status_is_a_protocol_version_error() {
    // A newer Host result status must not fold into the known retryable
    // `unknown` status. Raw status values cannot be represented in the HTTP
    // protojson fixture, so exercise the protobuf WebSocket query lane.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    access.host.lock().unwrap().query_status_raw = Some(99);
    let error = core
        .read_wait_state(&key("host-1", "session-1"))
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn a_wait_result_without_state_is_a_protocol_version_error() {
    // A wait result without its required state is an incomplete response
    // shape, never an internal failure.
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().wait_omit_state = true;
    let key = key("host-1", "session-1");
    let error = core.read_wait_state(&key).await.unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
    let error = core.wait_session(&key, 3000).await.unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}

#[tokio::test]
async fn transport_tls_config_is_shared_between_http_and_websocket() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.config.write().unwrap().as_mut().unwrap().ws_url =
        Some("wss://access.example.test/v1/ws".into());
    let config = core.require_config().unwrap();
    let settings = core.ws_settings(&config).unwrap();
    assert!(settings.secure());
    let shared = core.tls_client_config(false).unwrap();
    assert!(
        Arc::ptr_eq(
            settings.tls.as_ref().expect("secure settings share TLS"),
            &shared
        ),
        "the WebSocket settings must reuse Core's cached rustls configuration"
    );
    assert!(
        Arc::ptr_eq(&shared, &core.tls_client_config(false).unwrap()),
        "repeated reads must return the same cached configuration"
    );
}

#[tokio::test]
async fn reset_reconnect_rebuilds_the_http_pool_but_keeps_tls_sessions() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let _ = core.http_clients().unwrap();
    let before = core
        .http_pool_builds
        .load(std::sync::atomic::Ordering::SeqCst);
    let tls = core.tls_client_config(false).unwrap();

    core.reset_reconnect("host-1");
    let _ = core.http_clients().unwrap();

    assert!(
        core.http_pool_builds
            .load(std::sync::atomic::Ordering::SeqCst)
            > before,
        "a foreground resume must force a fresh HTTP pool instead of reusing frozen sockets"
    );
    assert!(
        Arc::ptr_eq(&tls, &core.tls_client_config(false).unwrap()),
        "invalidating the pool must preserve the shared TLS session cache"
    );
}

#[tokio::test]
async fn a_transport_reconnect_reuses_the_end_to_end_channel() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    assert_eq!(
        core.list_sessions("host-1").await.unwrap().sessions.len(),
        1
    );
    let channel_id = core
        .runtime
        .channel("host-1")
        .expect("the first query installs a channel")
        .channel_id()
        .to_owned();
    let steps = access.host.lock().unwrap().channel_handshake_steps;

    core.disconnect_host("host-1");
    tokio::time::timeout(Duration::from_secs(5), async {
        while core.connections.running("host-1").is_some() {
            tokio::time::sleep(Duration::from_millis(10)).await;
        }
    })
    .await
    .expect("the stopped transport must wind down");

    let channel = core.ensure_channel("host-1", false).await.unwrap();
    assert_eq!(
        channel.channel_id(),
        channel_id,
        "a client WebSocket reconnect must not discard the Hub-held channel"
    );
    assert_eq!(
        access.host.lock().unwrap().channel_handshake_steps,
        steps,
        "reusing the channel must not run another SIGMA-I handshake"
    );
}
