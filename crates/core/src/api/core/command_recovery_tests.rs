use super::test_support::{core, key};
use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::OnlineStatus;
use crate::api::PairingDecision;

#[tokio::test]
async fn lost_submit_receipts_are_recoverable_after_reopening_without_another_native_action() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(matches!(
        core.send_message(&key("host-1", "session-1"), "fixture")
            .await,
        Err(CoreError::Unavailable(_))
    ));
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].host_id, "host-1");
    assert_eq!(pending[0].status, OnlineStatus::Unknown);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    assert_eq!(reopened.pending_commands().unwrap(), pending);
    access.host.lock().unwrap().drop_command_receipts = false;
    let recovered = reopened
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    assert_eq!(recovered.request_id, pending[0].request_id);
    assert_eq!(recovered.command_id, pending[0].command_id);
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(recovered.message_id.as_deref(), Some("message-1"));
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert!(reopened.pending_commands().unwrap().is_empty());
    assert!(matches!(
        reopened.recover_pending_command("missing").await,
        Err(CoreError::NotFound(_))
    ));
}

#[tokio::test]
async fn uncertain_recovery_preserves_authority_closed_and_reauth_outcomes() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());

    for (error, expected_code) in [
        (
            CoreError::AuthorityClosed("host_removed".into()),
            "authority_closed",
        ),
        (CoreError::Revoked, "revoked"),
        (CoreError::RevokedRetentionUnverified, "revoked"),
        (CoreError::AuthenticationRequired, "authentication_required"),
        (CoreError::AuthorizationExpired, "authorization_expired"),
    ] {
        let mapped = core.uncertain_recovery_error(error);
        assert_eq!(
            mapped.code(),
            expected_code,
            "{expected_code} must stay actionable during recovery"
        );
        assert_eq!(mapped.action(), "reauth", "{expected_code}");
        assert!(
            !mapped.device_authorization_lost(),
            "{expected_code} must not trigger channel-recovery resubmission"
        );
    }

    let mapped = core.uncertain_recovery_error(CoreError::HostRejected);
    assert!(
        matches!(mapped, CoreError::UnknownResult),
        "a Host-scoped refusal during recovery stays a safe unknown"
    );
}

#[tokio::test]
async fn service_denial_preserves_pending_work_and_drafts_across_restart() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.save_draft("host-1", "session-1", "draft retained across denial")
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    let config_before = std::fs::read(dir.path().join("config.json")).unwrap();
    let token = secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .unwrap();
    let cache_key = secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .unwrap();

    access.revoke();
    assert!(matches!(core.hosts().await, Err(CoreError::Revoked)));
    assert!(matches!(
        core.sessions("host-1").await,
        Err(CoreError::Revoked)
    ));
    assert_eq!(core.pending_commands().unwrap(), pending);

    let options = CoreOptions {
        data_dir: dir.path().to_path_buf(),
        secrets: secrets.clone(),
    };
    drop(core);
    let reopened = Core::new(options.clone()).unwrap();
    // Restart keeps the pending observation and every local artifact; it does
    // not interpret service denial as a confirmed revocation.
    assert!(reopened.is_paired());
    assert!(!reopened.runtime().is_revoked());
    assert_eq!(
        reopened.local_revocation_state().unwrap(),
        Some("revocation_pending")
    );
    assert_eq!(reopened.pending_commands().unwrap(), pending);
    assert_eq!(
        std::fs::read(dir.path().join("config.json")).unwrap(),
        config_before
    );
    assert!(dir.path().join("cache.sqlite3").exists());
    assert_eq!(
        secrets
            .load(&crate::security::keys::device_token(&paired.device_id))
            .unwrap()
            .unwrap(),
        token
    );
    assert_eq!(
        secrets
            .load(&crate::security::keys::cache_key(&paired.device_id))
            .unwrap()
            .unwrap(),
        cache_key
    );
    assert_eq!(
        reopened
            .load_draft("host-1", "session-1")
            .unwrap()
            .as_deref(),
        Some("draft retained across denial")
    );

    // A successful reconnect reconciles the observation; the original pending
    // command is still recoverable by its retained identity.
    access.host.lock().unwrap().revoked = false;
    access.host.lock().unwrap().drop_command_receipts = false;
    assert_eq!(reopened.hosts().await.unwrap().len(), 1);
    assert_eq!(reopened.local_revocation_state().unwrap(), None);
    let recovered = reopened
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    assert_eq!(recovered.command_id, pending[0].command_id);
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert!(reopened.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn recovery_rejects_a_changed_host_key_before_msg3_and_preserves_the_paired_profile() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    let config = std::fs::read(dir.path().join("config.json")).unwrap();
    let original = {
        let mut host = access.host.lock().unwrap();
        host.drop_channel();
        std::mem::replace(
            &mut host.identity,
            crate::security::StaticIdentity::generate(),
        )
    };
    let before = access.host.lock().unwrap().request_traces.len();
    assert!(matches!(
        core.recover_pending_command(&pending[0].request_id).await,
        Err(CoreError::FingerprintMismatch { .. })
    ));
    assert_eq!(
        access.host.lock().unwrap().request_traces.len(),
        before + 1,
        "Host key must be checked before sending the device's Noise msg3"
    );
    assert_eq!(core.pending_commands().unwrap(), pending);
    assert_eq!(
        std::fs::read(dir.path().join("config.json")).unwrap(),
        config
    );
    assert!(core.is_paired());
    assert!(!secrets.is_empty());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    {
        let mut host = access.host.lock().unwrap();
        host.identity = original;
        host.drop_channel();
    }
    assert_eq!(
        core.recover_pending_command(&pending[0].request_id)
            .await
            .unwrap()
            .status,
        OnlineStatus::Succeeded
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn recovery_refuses_another_device_or_access_and_preserves_the_intent() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let cache = core.cache().unwrap();
    cache
        .record_command_intent(
            "wrong-device",
            "c1",
            "host-1",
            "another-device",
            access.url().as_str(),
            core.current_config()
                .unwrap()
                .host_fingerprint
                .as_deref()
                .unwrap(),
        )
        .unwrap();
    cache
        .record_command_intent(
            "wrong-access",
            "c2",
            "host-1",
            &paired.device_id,
            "https://another-access.test/",
            core.current_config()
                .unwrap()
                .host_fingerprint
                .as_deref()
                .unwrap(),
        )
        .unwrap();
    cache
        .record_command_intent(
            "wrong-pin",
            "c3",
            "host-1",
            &paired.device_id,
            access.url().as_str(),
            &"0".repeat(64),
        )
        .unwrap();
    for request_id in ["wrong-device", "wrong-access", "wrong-pin"] {
        assert!(matches!(
            core.recover_pending_command(request_id).await,
            Err(CoreError::Conflict(_))
        ));
    }
    assert_eq!(core.pending_commands().unwrap().len(), 3);
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    assert!(access.host.lock().unwrap().request_traces.is_empty());
}

#[tokio::test]
async fn recovery_rejects_mismatched_receipt_identity_and_domain_errors_without_erasing_intent() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    let entry = &pending[0];
    for field in 0..3 {
        {
            let mut host = access.host.lock().unwrap();
            let state = host.request_mut(&entry.request_id).unwrap();
            match field {
                0 => state.host_id = "wrong".into(),
                1 => state.device_id = "wrong".into(),
                _ => state.command_id = "wrong".into(),
            }
        }
        assert!(matches!(
            core.recover_pending_command(&entry.request_id).await,
            Err(CoreError::Security(_))
        ));
        assert_eq!(core.pending_commands().unwrap(), pending);
        let mut host = access.host.lock().unwrap();
        let state = host.request_mut(&entry.request_id).unwrap();
        state.host_id = entry.host_id.clone();
        state.device_id = entry.device_id.clone();
        state.command_id = entry.command_id.clone();
    }
    access.host.lock().unwrap().query_error =
        Some(whalerein_proto::ErrorCode::UnsupportedCapability);
    assert!(core
        .recover_pending_command(&entry.request_id)
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap(), pending);
    assert!(core.is_paired());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    access.host.lock().unwrap().query_error = None;
    let recovered = core
        .recover_pending_command(&entry.request_id)
        .await
        .unwrap();
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(recovered.delivery_id.as_deref(), Some("delivery-1"));
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn lost_model_receipt_recovers_original_effect_without_resubmission() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .select_session_model(
            &key("host-1", "session-1"),
            "provider",
            "model",
            Some("high")
        )
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.drop_command_receipts = false;
        host.model_observed = Some("later-local-model".into());
    }
    let observed = reopened
        .read_session_model(&key("host-1", "session-1"))
        .await
        .unwrap();
    assert_eq!(observed.next.unwrap().model, "later-local-model");
    let recovered = reopened
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    let receipt = recovered.model_selection.unwrap();
    let selection = receipt.selected.unwrap();
    assert_eq!(selection.model, "model");
    assert_eq!(selection.effort.as_deref(), Some("high"));
    assert_eq!(receipt.default_persistence, "unconfirmed");
    assert_eq!(receipt.effect_scope, "session_and_source_default_attempt");
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn create_recovers_same_confirmed_receipt_after_lost_response_and_core_restart() {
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
        host.drop_command_receipts = true;
    }
    assert!(core
        .create_session("host-1", crate::api::CreateSessionInput::default())
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    access.host.lock().unwrap().drop_command_receipts = false;
    let recovered = reopened
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    assert_eq!(recovered.lifecycle_receipt.unwrap().session_id, "created-1");
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert!(reopened.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn lost_question_answer_receipts_recover_without_another_source_call() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let question = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    assert!(core
        .answer_question(&key("host-1", "session-1"), &question, vec![answer])
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    access.host.lock().unwrap().drop_command_receipts = false;
    let recovered = reopened
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(
        recovered.question_receipt.unwrap().phase,
        "QUESTION_REPLY_QUEUED"
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert!(reopened.pending_commands().unwrap().is_empty());
}

/// A caller-supplied command id is the durable identity. Resubmitting it under
/// a fresh request id is rejected by Access for that new identity, but WIRE
/// requires the caller to recover the durable outcome by command id instead of
/// treating the rejection as a failed or forbidden command.
#[tokio::test]
async fn a_duplicate_command_under_a_new_request_recovers_the_durable_outcome() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // Production submits controls on the WebSocket request lane; the legacy
    // HTTP fixture does not implement Access's strict duplicate receipt.
    core.use_ws_queries();
    core.sessions("host-1").await.unwrap();
    let question = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let first = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &question,
            vec![answer.clone()],
            Some("stable-answer"),
        )
        .await
        .expect("first answer");
    assert_eq!(first.command_id, "stable-answer");
    assert_eq!(first.status, OnlineStatus::Succeeded);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);

    access
        .host
        .lock()
        .unwrap()
        .reject_duplicate_command_receipts = true;
    let recovered = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &question,
            vec![answer],
            Some("stable-answer"),
        )
        .await
        .expect("a rejected duplicate must recover the durable outcome by command id");
    assert_eq!(recovered.command_id, "stable-answer");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(
        recovered
            .question_receipt
            .as_ref()
            .map(|receipt| receipt.phase.as_str()),
        Some("QUESTION_REPLY_QUEUED")
    );
    {
        let host = access.host.lock().unwrap();
        assert_eq!(
            host.duplicate_command_rejections, 1,
            "the fake Access duplicate branch must have run"
        );
        assert_eq!(
            host.commands_seen, 1,
            "the duplicate command identity must not execute twice"
        );
    }
    assert!(core.pending_commands().unwrap().is_empty());
}

/// A duplicate command id submitted under a fresh request id while the
/// original request is still pending must settle that original identity. The
/// rejected request identity registered no durable row, so leaving it behind
/// would report the same command twice in `operation list` while the original
/// pending identity never settles.
#[tokio::test]
async fn a_duplicate_command_settles_the_original_pending_request_identity() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let payload = RequestPayload {
        payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: "session-1".into(),
                text: "fixture".into(),
                ..Default::default()
            },
        )),
    };
    // The first submission is durable on the Host, but its local projection is
    // lost (modelled by restoring the pending status): the original request
    // identity R1 stays pending while the command is already durable.
    let first = core
        .control_with_identity(
            "host-1",
            payload.clone(),
            Some("stable-command"),
            Some("r1"),
        )
        .await
        .expect("first submission");
    assert_eq!(first.command_id, "stable-command");
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    core.cache()
        .unwrap()
        .put_command("r1", "stable-command", OnlineStatus::Unknown, None)
        .unwrap();
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].request_id, "r1");
    assert_eq!(pending[0].status, OnlineStatus::Unknown);

    access
        .host
        .lock()
        .unwrap()
        .reject_duplicate_command_receipts = true;
    let recovered = core
        .control_with_identity("host-1", payload, Some("stable-command"), Some("r2"))
        .await
        .expect("a rejected duplicate must recover the durable outcome");
    assert_eq!(
        recovered.request_id, "r1",
        "the recovered outcome must settle the original identity"
    );
    assert_eq!(recovered.command_id, "stable-command");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    let cache = core.cache().unwrap();
    assert_eq!(
        cache.get_command("r1").unwrap(),
        Some(("stable-command".into(), "succeeded".into(), None)),
        "the original pending identity must settle"
    );
    assert_eq!(
        cache.get_command("r2").unwrap(),
        None,
        "the rejected duplicate identity must not remain as a row"
    );
    assert!(core.pending_commands().unwrap().is_empty());
    let host = access.host.lock().unwrap();
    assert_eq!(host.duplicate_command_rejections, 1);
    assert_eq!(
        host.commands_seen, 1,
        "the durable command identity must not execute twice"
    );
}

/// The CLI re-reads the current batch on a retry. When the first answer
/// advanced the batch but it is still answerable, the recovered receipt may
/// carry the original phase (`QUESTION_SETTLED`) rather than the phase derived
/// from the re-read batch (`QUESTION_REPLY_QUEUED`).
#[tokio::test]
async fn a_duplicate_answer_recovers_after_the_re_read_batch_advanced() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionOpen;
    let original = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let first = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &original,
            vec![answer.clone()],
            Some("stable-answer"),
        )
        .await
        .expect("first answer");
    assert_eq!(
        first
            .question_receipt
            .as_ref()
            .map(|receipt| receipt.phase.as_str()),
        Some("QUESTION_SETTLED")
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);

    access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionContinued;
    access
        .host
        .lock()
        .unwrap()
        .reject_duplicate_command_receipts = true;
    let advanced = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    assert_eq!(advanced.phase, "QUESTION_CONTINUED");
    let recovered = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &advanced,
            vec![answer],
            Some("stable-answer"),
        )
        .await
        .expect("a recovered answer receipt keeps its original phase");
    assert_eq!(recovered.command_id, "stable-answer");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(
        recovered
            .question_receipt
            .as_ref()
            .map(|receipt| receipt.phase.as_str()),
        Some("QUESTION_SETTLED")
    );
    {
        let host = access.host.lock().unwrap();
        assert_eq!(
            host.duplicate_command_rejections, 1,
            "the fake Access duplicate branch must have run"
        );
        assert_eq!(
            host.commands_seen, 1,
            "the duplicate command identity must not execute twice"
        );
    }
    assert!(core.pending_commands().unwrap().is_empty());
}

/// A rejected receipt must name the command identity the caller submitted.
/// A foreign command id is a security mismatch, not authority to recover that
/// other command, and must not probe the Host journal at all.
#[tokio::test]
async fn a_rejected_receipt_naming_a_foreign_command_id_is_not_used_for_recovery() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let question = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let first = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &question,
            vec![answer.clone()],
            Some("stable-answer"),
        )
        .await
        .expect("first answer");
    assert_eq!(first.status, OnlineStatus::Succeeded);
    let probes_before = access.host.lock().unwrap().query_attempts;
    {
        let mut host = access.host.lock().unwrap();
        host.reject_duplicate_command_receipts = true;
        host.duplicate_rejection_command_id_override = Some("foreign-answer".into());
    }
    let error = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &question,
            vec![answer],
            Some("stable-answer"),
        )
        .await
        .expect_err("a rejected receipt naming another command must not recover it");
    match &error {
        CoreError::Security(message) => assert_eq!(
            message.as_str(),
            "request receipt identity mismatch",
            "the foreign receipt must be rejected by the receipt identity check before duplicate recovery"
        ),
        other => panic!("a foreign receipt identity must be a security failure, got {other:?}"),
    }
    {
        let host = access.host.lock().unwrap();
        assert_eq!(
            host.duplicate_command_rejections, 1,
            "the fake Access duplicate branch must have run"
        );
        assert_eq!(
            host.query_attempts, probes_before,
            "a foreign command id must fail before any Host journal probe"
        );
        assert_eq!(host.commands_seen, 1, "no second execution may occur");
    }
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].command_id, "stable-answer");
}

/// A CLI retry can recover a submitted answer without reading a current batch
/// (which may already be settled or gone). The Host journal is authoritative,
/// and absence is reported only when the Host proves it.
#[tokio::test]
async fn a_settled_answer_recovers_by_command_id_without_a_re_read() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionOpen;
    let original = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let first = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &original,
            vec![answer],
            Some("stable-answer"),
        )
        .await
        .expect("first answer");
    assert_eq!(first.status, OnlineStatus::Succeeded);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);

    // The batch is gone/advanced for the retry, and the first recovery probe
    // sees HostAccepted before the journal settles.
    access.host.lock().unwrap().question_phase = whalerein_proto::QuestionPhase::QuestionSettled;
    access.host.lock().unwrap().pending_result_polls = 1;
    let recovered = core
        .recover_answer_command(&key("host-1", "session-1"), "stable-answer")
        .await
        .expect("recover by command id")
        .expect("the Host journal proves the submitted answer");
    assert_eq!(recovered.command_id, "stable-answer");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(
        recovered
            .question_receipt
            .as_ref()
            .map(|receipt| receipt.phase.as_str()),
        Some("QUESTION_SETTLED")
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert!(core.pending_commands().unwrap().is_empty());

    // A truly fresh caller-supplied command id is proven absent by the Host
    // and can fall through to the normal guarded submission.
    assert!(core
        .recover_answer_command(&key("host-1", "session-1"), "fresh-answer")
        .await
        .unwrap()
        .is_none());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

/// A durable answer belongs to the session whose question it answered. A
/// caller cannot attribute that handle to another session by supplying its
/// session key and the same batch id.
#[tokio::test]
async fn recover_answer_command_rejects_a_locally_recorded_answer_from_another_session() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let batch = core
        .get_question(&key("host-1", "session-1"), "batch-1")
        .await
        .unwrap();
    let answer = crate::api::QuestionAnswer {
        id: "q".into(),
        selected: vec!["A".into()],
        custom: None,
    };
    let first = core
        .answer_question_with_id(
            &key("host-1", "session-1"),
            &batch,
            vec![answer],
            Some("stable-answer"),
        )
        .await
        .expect("first answer");
    assert_eq!(first.status, OnlineStatus::Succeeded);
    let queries_before = access.host.lock().unwrap().query_attempts;

    let recovered = core
        .recover_answer_command(&key("host-1", "session-2"), "stable-answer")
        .await;
    assert!(
        matches!(&recovered, Err(CoreError::Conflict(message)) if message.contains("another session")),
        "an answer handle recorded for session-1 must not be recovered through session-2: {recovered:?}"
    );
    assert_eq!(
        access.host.lock().unwrap().query_attempts,
        queries_before,
        "the session mismatch is refused from local provenance before Host recovery I/O"
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

/// A durable answer handle with no local session binding cannot be attributed
/// to the caller's session just because the caller supplies its batch id. This
/// covers a handle originated by another profile (or a legacy command whose
/// session scope was not recorded).
#[tokio::test]
async fn recover_answer_command_refuses_an_answer_without_local_session_binding() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let payload = whalerein_proto::ResponsePayload {
        payload: Some(whalerein_proto::response_payload::Payload::QuestionReceipt(
            whalerein_proto::QuestionReceipt {
                batch_id: "batch-1".into(),
                phase: whalerein_proto::QuestionPhase::QuestionSettled as i32,
            },
        )),
        ..Default::default()
    };
    access
        .host
        .lock()
        .unwrap()
        .seed_command_result("foreign-answer", payload);

    let recovered = core
        .recover_answer_command(&key("host-1", "session-1"), "foreign-answer")
        .await;
    assert!(
        matches!(recovered, Err(CoreError::UnknownResult)),
        "an answer handle without local session provenance must stay unassigned: {recovered:?}"
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
}

/// The answer recovery path must only surface answer handles. A command id
/// naming a durable non-answer command (for example a message send) must be
/// refused instead of being returned as a recovered answer.
#[tokio::test]
async fn recover_answer_command_refuses_a_durable_non_answer_command() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    let sent = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .expect("message command");
    assert_eq!(sent.status, OnlineStatus::Succeeded);
    assert!(sent.question_receipt.is_none());
    let recovered = core
        .recover_answer_command(&key("host-1", "session-1"), &sent.command_id)
        .await;
    assert!(
        matches!(&recovered, Err(CoreError::Conflict(message)) if message.contains("not a question answer")),
        "a durable non-answer command must be refused by answer recovery: {recovered:?}"
    );
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn recover_answer_command_locally_refuses_a_pending_non_answer_kind() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    // No Host outcome exists yet (the command is logically pending); the local
    // record's non-empty lifecycle kind already proves it cannot be an answer.
    let access_url = access.url();
    core.cache()
        .unwrap()
        .record_typed_command_intent(crate::cache::CommandIntent {
            request_id: "pending-create-request",
            command_id: "pending-create",
            host_id: "host-1",
            device_id: "device-1",
            access_url: access_url.as_str(),
            host_fingerprint: "",
            command_kind: "create",
            command_parent_session_id: "",
        })
        .unwrap();
    let before_commands = access.host.lock().unwrap().commands_seen;
    let recovered = core
        .recover_answer_command(&key("host-1", "session-1"), "pending-create")
        .await;
    assert!(
        matches!(&recovered, Err(CoreError::Conflict(message)) if message.contains("not a question answer")),
        "a locally recorded create/fork command must be refused as an answer even before Host recovery: {recovered:?}"
    );
    assert_eq!(
        access.host.lock().unwrap().commands_seen,
        before_commands,
        "the local kind refusal must happen before Host I/O"
    );
}

#[tokio::test]
async fn accepted_command_recovery_handshake_failure_remains_unknown_and_keeps_identity() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.drop_channel_after_command = true;
        host.reject_channel_handshakes = true;
    }
    let error = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unknown");
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert!(!pending[0].request_id.is_empty());
    assert!(!pending[0].command_id.is_empty());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert!(core.is_paired());
}

#[tokio::test]
async fn authenticated_recovery_preserves_a_confirmed_native_failure() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.drop_channel_after_command = true;
        host.settled_command_status = whalerein_proto::OnlineStatus::Failed;
    }
    let error = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .unwrap_err();
    assert!(!matches!(error, CoreError::UnknownResult));
    assert!(core.pending_commands().unwrap().is_empty());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn accepted_command_channel_reopen_failure_before_poll_remains_unknown() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.sessions("host-1").await.unwrap();
    let handle = core
        .control(
            "host-1",
            RequestPayload {
                payload: Some(whalerein_proto::request_payload::Payload::SendMessage(
                    whalerein_proto::SendMessage {
                        session_id: "session-1".into(),
                        text: "fixture".into(),
                        delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                        images: Vec::new(),
                        remote_refs: Vec::new(),
                        uploaded_files: Vec::new(),
                        inline_files: Vec::new(),
                    },
                )),
            },
        )
        .await
        .unwrap();
    assert_eq!(handle.status, OnlineStatus::HostAccepted);
    core.runtime.clear_channel("host-1");
    access.host.lock().unwrap().reject_channel_handshakes = true;
    let error = core
        .await_command_terminal("host-1", handle)
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unknown");
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn lifecycle_recovery_rejects_a_mismatched_access_request_identity() {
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
        host.drop_command_receipts = true;
    }
    assert!(core
        .create_session("host-1", crate::api::CreateSessionInput::default())
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    {
        let mut host = access.host.lock().unwrap();
        let state = host.request_mut(&pending[0].request_id).unwrap();
        state.request_id = "different-fixture-request".into();
        state.status = whalerein_proto::OnlineStatus::Failed as i32;
        state.error_code = whalerein_proto::ErrorCode::Unavailable as i32;
    }
    let recovered = core.recover_pending_command(&pending[0].request_id).await;
    assert!(matches!(recovered, Err(CoreError::Security(_))));
    assert_eq!(core.pending_commands().unwrap(), pending);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn authenticated_lifecycle_result_outweighs_conflicting_access_status() {
    for misleading in [
        whalerein_proto::OnlineStatus::Failed,
        whalerein_proto::OnlineStatus::Rejected,
        whalerein_proto::OnlineStatus::HostOffline,
    ] {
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
            host.drop_command_receipts = true;
        }
        assert!(core
            .create_session("host-1", crate::api::CreateSessionInput::default())
            .await
            .is_err());
        let pending = core.pending_commands().unwrap();
        assert_eq!(pending.len(), 1);
        {
            let mut host = access.host.lock().unwrap();
            let state = host.request_mut(&pending[0].request_id).unwrap();
            state.status = misleading as i32;
            state.error_code = whalerein_proto::ErrorCode::Unavailable as i32;
            host.drop_command_receipts = false;
        }
        let recovered = core
            .recover_pending_command(&pending[0].request_id)
            .await
            .unwrap();
        assert_eq!(recovered.lifecycle_receipt.unwrap().session_id, "created-1");
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
        assert!(core.pending_commands().unwrap().is_empty());
    }
}

#[tokio::test]
async fn lifecycle_access_failure_without_authenticated_host_keeps_unknown_intent() {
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
        host.drop_command_receipts = true;
    }
    assert!(core
        .create_session("host-1", crate::api::CreateSessionInput::default())
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    {
        let mut host = access.host.lock().unwrap();
        let state = host.request_mut(&pending[0].request_id).unwrap();
        state.status = whalerein_proto::OnlineStatus::Failed as i32;
        host.drop_command_receipts = false;
        host.reject_channel_handshakes = true;
    }
    assert!(matches!(
        core.recover_pending_command(&pending[0].request_id).await,
        Err(CoreError::UnknownResult)
    ));
    assert_eq!(core.pending_commands().unwrap(), pending);
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn lifecycle_authenticated_host_failure_settles_original_intent() {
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
        host.drop_command_receipts = true;
        host.settled_command_status = whalerein_proto::OnlineStatus::Failed;
    }
    assert!(core
        .create_session("host-1", crate::api::CreateSessionInput::default())
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    {
        let mut host = access.host.lock().unwrap();
        let state = host.request_mut(&pending[0].request_id).unwrap();
        state.status = whalerein_proto::OnlineStatus::Failed as i32;
        host.drop_command_receipts = false;
    }
    assert!(matches!(
        core.recover_pending_command(&pending[0].request_id).await,
        Err(CoreError::Host { .. })
    ));
    assert!(core.pending_commands().unwrap().is_empty());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
}

#[tokio::test]
async fn lifecycle_negative_receipt_recovers_authenticated_host_success_without_retry() {
    for misleading in [
        whalerein_proto::OnlineStatus::Rejected,
        whalerein_proto::OnlineStatus::HostOffline,
    ] {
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
            host.command_receipt_status_override = Some(misleading);
        }
        let handle = core
            .create_session("host-1", crate::api::CreateSessionInput::default())
            .await
            .unwrap();
        assert_eq!(handle.lifecycle_receipt.unwrap().session_id, "created-1");
        assert_eq!(access.host.lock().unwrap().commands_seen, 1);
        assert!(core.pending_commands().unwrap().is_empty());
    }
}

#[tokio::test]
async fn revocation_retains_only_opaque_unconfirmed_identity_and_clears_credentials() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "synthetic private fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    core.revoke().await.unwrap();
    assert!(!core.is_paired());
    assert!(!dir.path().join("cache.sqlite3").exists());
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
    let identities = core.unconfirmed_revoked_commands().unwrap();
    assert_eq!(identities, vec![pending[0].request_id.clone()]);
    let bytes = std::fs::read(
        dir.path()
            .join("unconfirmed-commands")
            .join("identities.json"),
    )
    .unwrap();
    let text = String::from_utf8(bytes).unwrap();
    for sensitive in [
        &pending[0].command_id,
        &pending[0].host_id,
        &pending[0].device_id,
        &pending[0].access_url,
        &pending[0].host_fingerprint,
    ] {
        assert!(!sensitive.is_empty());
        assert!(!text.contains(sensitive));
    }
    assert!(!text.contains("synthetic private fixture"));
    let reopened = Core::new(core.options.clone()).unwrap();
    assert_eq!(reopened.unconfirmed_revoked_commands().unwrap(), identities);
    reopened
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert!(matches!(
        reopened.recover_pending_command(&identities[0]).await,
        Err(CoreError::NotFound(_))
    ));
    assert_eq!(reopened.unconfirmed_revoked_commands().unwrap(), identities);
}

#[cfg(unix)]
#[tokio::test]
async fn revocation_storage_failure_still_clears_credentials_and_reports_failure() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    std::fs::write(dir.path().join("unconfirmed-commands"), b"obstruction").unwrap();
    assert!(matches!(core.revoke().await, Err(CoreError::Internal(_))));
    assert!(!core.is_paired());
    assert!(core.revoked_identity_retention_unverified().unwrap());
    let reopened = Core::new(core.options.clone()).unwrap();
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
    assert!(!dir.path().join("cache.sqlite3").exists());
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn revocation_loads_dormant_cache_before_preserving_identity() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let request = core.pending_commands().unwrap()[0].request_id.clone();
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    reopened.revoke().await.unwrap();
    assert_eq!(
        reopened.unconfirmed_revoked_commands().unwrap(),
        vec![request]
    );
    assert!(!dir.path().join("cache.sqlite3").exists());
}

#[tokio::test]
async fn revoked_admission_fence_rejects_old_cache_and_survives_repair() {
    use whalerein_proto::{request_payload, Interrupt, RequestPayload};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let old_process = Core::new(core.options.clone()).unwrap();
    let channel = old_process.ensure_channel("host-1", false).await.unwrap();
    let service = old_process.command_service().await.unwrap();
    let payload = || RequestPayload {
        payload: Some(request_payload::Payload::Interrupt(Interrupt {
            session_id: "session-1".into(),
        })),
    };
    super::revoked_commands::write_marker(dir.path(), "confirmed").unwrap();
    assert!(matches!(
        service
            .control("host-1", &paired.device_id, &channel, payload())
            .await,
        Err(CoreError::Revoked)
    ));
    std::fs::remove_file(dir.path().join("admission-revoked")).unwrap();
    core.revoke().await.unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    assert!(matches!(
        service
            .control("host-1", &paired.device_id, &channel, payload())
            .await,
        Err(CoreError::Revoked)
    ));
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
}

#[tokio::test]
async fn interrupted_revocation_resumes_snapshot_and_cleanup_on_reopen() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    super::revoked_commands::write_marker(dir.path(), "confirmed").unwrap();
    let options = core.options.clone();
    drop(core);
    let error = Core::new(options.clone()).err().unwrap();
    assert!(error.to_string().contains("unable to verify"));
    let reopened = Core::new(options).unwrap();
    assert!(!reopened.is_paired());
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
    assert!(reopened.unconfirmed_revoked_commands().unwrap().is_empty());
    assert!(!dir.path().join("cache.sqlite3").exists());
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn revocation_fence_write_failure_does_not_revoke_without_durable_intent() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let request = core.pending_commands().unwrap()[0].request_id.clone();
    let original_cache = core.cache().unwrap();
    std::fs::create_dir(dir.path().join("admission-revoked")).unwrap();
    assert!(matches!(core.revoke().await, Err(CoreError::Internal(_))));
    assert!(core.is_paired());
    assert!(core.pending_commands().is_err());
    assert_eq!(
        original_cache.pending_commands().unwrap()[0].request_id,
        request
    );
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_some());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_some());
}

#[tokio::test]
async fn pending_admission_rechecks_fence_after_lock_is_released() {
    use whalerein_proto::{request_payload, Interrupt, RequestPayload};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let channel = core.ensure_channel("host-1", false).await.unwrap();
    let service = core.command_service().await.unwrap();
    let held = crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    // Publish the revocation fence while the admission lock is held. The
    // worker can only acquire the lock after the release below, so the test
    // observes the recheck deterministically instead of racing the marker
    // write against coverage-instrumented scheduling.
    super::revoked_commands::write_marker(dir.path(), "confirmed").unwrap();
    let (started_tx, started_rx) = std::sync::mpsc::channel();
    let worker = std::thread::spawn(move || {
        let runtime = tokio::runtime::Builder::new_current_thread()
            .enable_all()
            .build()
            .unwrap();
        started_tx.send(()).unwrap();
        runtime.block_on(service.control(
            "host-1",
            &paired.device_id,
            &channel,
            RequestPayload {
                payload: Some(request_payload::Payload::Interrupt(Interrupt {
                    session_id: "session-1".into(),
                })),
            },
        ))
    });
    started_rx.recv().unwrap();
    drop(held);
    assert!(matches!(worker.join().unwrap(), Err(CoreError::Revoked)));
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
}

#[cfg(unix)]
#[tokio::test]
async fn revocation_attempts_every_secret_delete_and_retries_after_reopen() {
    use crate::api::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct FaultStore {
        inner: MemorySecretStore,
        failed: Mutex<Option<String>>,
        seen: Mutex<Vec<String>>,
    }
    impl SecretStore for FaultStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            self.inner.load(key)
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.seen.lock().unwrap().push(key.to_owned());
            if self.failed.lock().unwrap().as_deref() == Some(key) {
                Err(SecretError::Failed)
            } else {
                self.inner.delete(key)
            }
        }
    }
    for kind in ["token", "cache", "salt"] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FaultStore::default());
        let core = Core::new(CoreOptions {
            data_dir: dir.path().into(),
            secrets: store.clone(),
        })
        .unwrap();
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        let keys = [
            crate::security::keys::device_token(&paired.device_id),
            crate::security::keys::cache_key(&paired.device_id),
            crate::security::keys::diagnostic_salt(&paired.device_id),
        ];
        let index = match kind {
            "token" => 0,
            "cache" => 1,
            _ => 2,
        };
        store.save(&keys[2], b"fixture").unwrap();
        *store.failed.lock().unwrap() = Some(keys[index].clone());
        store.seen.lock().unwrap().clear();
        assert!(core.revoke().await.is_err());
        for key in &keys {
            assert!(store.seen.lock().unwrap().contains(key));
        }
        for (i, key) in keys.iter().enumerate() {
            assert_eq!(store.load(key).unwrap().is_some(), i == index);
        }
        assert!(!dir.path().join("cache.sqlite3").exists());
        assert!(!dir.path().join("config.json").exists());
        *store.failed.lock().unwrap() = None;
        let reopened = Core::new(core.options.clone()).unwrap();
        assert!(!reopened.is_paired());
        for key in &keys {
            assert!(store.load(key).unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn uncertain_revocation_reopens_without_false_revoked_and_can_retry() {
    for drop_after in [false, true] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        {
            let mut host = access.host.lock().unwrap();
            host.fail_revoke_before = !drop_after;
            host.drop_revoke_receipt = drop_after;
        }
        assert!(core.revoke().await.is_err());
        assert!(core.is_paired());
        assert!(core.authorization_verification_pending().unwrap());
        let reopened = Core::new(core.options.clone()).unwrap();
        assert!(reopened.is_paired());
        assert!(reopened.authorization_verification_pending().unwrap());
        {
            let mut host = access.host.lock().unwrap();
            host.fail_revoke_before = false;
            host.drop_revoke_receipt = false;
        }
        if drop_after {
            assert!(matches!(
                reopened.revoke().await,
                Err(CoreError::RevokedRetentionUnverified)
            ));
        } else {
            reopened.revoke().await.unwrap();
        }
        assert!(reopened.revoked_identity_retention_unverified().unwrap());
        assert!(!reopened.is_paired());
        assert!(!reopened.authorization_verification_pending().unwrap());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn revocation_reports_cache_sidecar_and_config_cleanup_errors_and_retries() {
    for target in [
        "cache.sqlite3-journal",
        "cache.sqlite3-wal",
        "cache.sqlite3-shm",
        "config.json",
    ] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        let path = dir.path().join(target);
        if path.exists() {
            std::fs::remove_file(&path).unwrap();
        }
        std::fs::create_dir(&path).unwrap();
        assert!(core.clear_local_pairing(&paired.device_id).is_err());
        assert!(core.options.data_dir.join("admission-revoked").exists());
        assert!(!dir.path().join("cache.sqlite3").exists());
        std::fs::remove_dir(&path).unwrap();
        let reopened = Core::new(core.options.clone()).unwrap();
        assert!(!reopened.is_paired());
        assert!(!path.exists());
    }
}

#[tokio::test]
async fn held_profile_lock_does_not_block_executor_and_wait_is_cancellable() {
    use whalerein_proto::{request_payload, Interrupt, RequestPayload};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let channel = core.ensure_channel("host-1", false).await.unwrap();
    let service = core.command_service().await.unwrap();
    let held = crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let observed = std::sync::Arc::new(std::sync::atomic::AtomicBool::new(false));
    let flag = observed.clone();
    tokio::spawn(async move {
        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
        flag.store(true, std::sync::atomic::Ordering::SeqCst);
    });
    let result = tokio::time::timeout(
        std::time::Duration::from_millis(75),
        service.control(
            "host-1",
            &paired.device_id,
            &channel,
            RequestPayload {
                payload: Some(request_payload::Payload::Interrupt(Interrupt {
                    session_id: "session-1".into(),
                })),
            },
        ),
    )
    .await;
    assert!(result.is_err());
    assert!(observed.load(std::sync::atomic::Ordering::SeqCst));
    drop(held);
    tokio::time::sleep(std::time::Duration::from_millis(20)).await;
    assert_eq!(access.host.lock().unwrap().commands_seen, 0);
    assert!(core.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn confirmed_revocation_cleans_even_when_secret_load_fails() {
    use crate::api::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct FaultStore {
        inner: MemorySecretStore,
        failed: Mutex<Option<String>>,
        deleted: Mutex<Vec<String>>,
    }
    impl SecretStore for FaultStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            if self.failed.lock().unwrap().as_deref() == Some(key) {
                Err(SecretError::Failed)
            } else {
                self.inner.load(key)
            }
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.deleted.lock().unwrap().push(key.to_owned());
            self.inner.delete(key)
        }
    }
    for kind in ["token", "cache"] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FaultStore::default());
        let core = Core::new(CoreOptions {
            data_dir: dir.path().into(),
            secrets: store.clone(),
        })
        .unwrap();
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        core.pending_commands().unwrap();
        let keys = [
            crate::security::keys::device_token(&paired.device_id),
            crate::security::keys::cache_key(&paired.device_id),
            crate::security::keys::diagnostic_salt(&paired.device_id),
        ];
        let marker = format!("pending:revoke:{}", "a".repeat(32));
        super::revoked_commands::write_marker(dir.path(), &marker).unwrap();
        *store.failed.lock().unwrap() = Some(keys[if kind == "token" { 0 } else { 1 }].clone());
        let result = core.clear_local_pairing_inner(&paired.device_id, false, Some(&marker));
        assert!(result.is_ok());
        for key in &keys {
            assert!(store.deleted.lock().unwrap().contains(key));
        }
        assert!(!dir.path().join("cache.sqlite3").exists());
        assert!(!dir.path().join("config.json").exists());
        *store.failed.lock().unwrap() = None;
        let reopened = Core::new(core.options.clone()).unwrap();
        assert!(!reopened.is_paired());
        for key in &keys {
            assert!(store.load(key).unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn remote_revocation_cleans_when_secret_load_breaks_after_delete() {
    use crate::api::test_support::FakeHost;
    use crate::api::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::{Arc, Mutex};
    struct FaultStore {
        inner: MemorySecretStore,
        host: Arc<Mutex<FakeHost>>,
        failed: Mutex<Option<String>>,
    }
    impl SecretStore for FaultStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            if self.host.lock().unwrap().revoked
                && self.failed.lock().unwrap().as_deref() == Some(key)
            {
                Err(SecretError::Failed)
            } else {
                self.inner.load(key)
            }
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            self.inner.delete(key)
        }
    }
    for (kind, cold) in [("token", false), ("cache", false), ("cache", true)] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let store = Arc::new(FaultStore {
            inner: MemorySecretStore::new(),
            host: access.host.clone(),
            failed: Mutex::new(None),
        });
        let core = Core::new(CoreOptions {
            data_dir: dir.path().into(),
            secrets: store.clone(),
        })
        .unwrap();
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        core.pending_commands().unwrap();
        let core = if cold {
            let options = core.options.clone();
            drop(core);
            Core::new(options).unwrap()
        } else {
            core
        };
        let keys = [
            crate::security::keys::device_token(&paired.device_id),
            crate::security::keys::cache_key(&paired.device_id),
            crate::security::keys::diagnostic_salt(&paired.device_id),
        ];
        *store.failed.lock().unwrap() = Some(keys[if kind == "token" { 0 } else { 1 }].clone());
        let result = core.revoke().await;
        result.unwrap();
        assert!(!core.revoked_identity_retention_unverified().unwrap());
        assert!(!dir.path().join("cache.sqlite3").exists());
        assert!(!dir.path().join("config.json").exists());
        *store.failed.lock().unwrap() = None;
        let reopened = Core::new(core.options.clone()).unwrap();
        assert!(!reopened.is_paired());
        for key in &keys {
            assert!(store.load(key).unwrap().is_none());
        }
    }
}

#[tokio::test]
async fn stale_startup_fence_cannot_clear_new_grant_or_new_pending_intent() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.revoke().await.unwrap();
    let stale = Core::new(core.options.clone()).unwrap();
    let marker = super::revoked_commands::marker(dir.path())
        .unwrap()
        .unwrap();
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let new_pending = format!("pending:revoke:{}", "f".repeat(32));
    super::revoked_commands::write_marker(dir.path(), &new_pending).unwrap();
    stale
        .resume_unconfigured_revocation(&paired.device_id, &marker)
        .unwrap();
    assert!(stale.is_paired());
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_some());
    assert_eq!(
        super::revoked_commands::marker(dir.path())
            .unwrap()
            .as_deref(),
        Some(new_pending.as_str())
    );
}

#[tokio::test]
async fn restart_after_uncertain_snapshot_never_claims_retention_succeeded() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    super::revoked_commands::write_marker(dir.path(), "confirmed").unwrap();
    let options = core.options.clone();
    drop(core);
    secrets
        .delete(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap();
    std::fs::remove_file(dir.path().join("cache.sqlite3")).unwrap();
    let error = Core::new(options.clone()).err().unwrap();
    assert!(error.to_string().contains("unable to verify"));
    let reopened = Core::new(options).unwrap();
    assert!(!reopened.is_paired());
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
}

#[cfg(unix)]
#[tokio::test]
async fn cleanup_unlinks_only_the_locked_profile_after_path_replacement() {
    use std::os::unix::fs::symlink;
    let access = FakeAccess::start().await;
    let parent = tempfile::tempdir().unwrap();
    let original = parent.path().join("profile");
    let moved = parent.path().join("moved");
    let outside = tempfile::tempdir().unwrap();
    let (core, _) = core(&original);
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let guard = crate::security::device::ProfileLock::acquire_admission_waiting(&original).unwrap();
    std::fs::write(outside.path().join("config.json"), b"external-config").unwrap();
    std::fs::write(outside.path().join("cache.sqlite3"), b"external-cache").unwrap();
    std::fs::rename(&original, &moved).unwrap();
    symlink(outside.path(), &original).unwrap();
    core.clear_local_pairing_credentials(&paired.device_id, guard.directory(), None)
        .unwrap();
    assert!(!moved.join("config.json").exists());
    assert_eq!(
        std::fs::read(outside.path().join("config.json")).unwrap(),
        b"external-config"
    );
    assert_eq!(
        std::fs::read(outside.path().join("cache.sqlite3")).unwrap(),
        b"external-cache"
    );
}

#[cfg(unix)]
#[tokio::test]
async fn cleanup_never_mutates_an_untrusted_open_sqlite_connection() {
    use std::sync::Arc;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let external = Arc::new(
        crate::cache::Cache::open(&outside.path().join("foreign.sqlite3"), [0u8; 32]).unwrap(),
    );
    external
        .put_command(
            "fixture-request",
            "fixture-command",
            OnlineStatus::Unknown,
            None,
        )
        .unwrap();
    *core.cache.lock().unwrap() = Some(external.clone());
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    core.clear_local_pairing_credentials(&paired.device_id, guard.directory(), None)
        .unwrap();
    assert!(external.get_command("fixture-request").unwrap().is_some());
    assert!(!dir.path().join("config.json").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn cleanup_does_not_modify_untrusted_wal_when_last_cache_reference_drops() {
    use std::sync::Arc;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let outside = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let path = outside.path().join("foreign.sqlite3");
    let external = Arc::new(crate::cache::Cache::open(&path, [0u8; 32]).unwrap());
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch("PRAGMA journal_mode=WAL;")
            .unwrap();
    }
    external
        .put_command(
            "fixture-request",
            "fixture-command",
            OnlineStatus::Unknown,
            None,
        )
        .unwrap();
    let wal = outside.path().join("foreign.sqlite3-wal");
    let before_db = std::fs::read(&path).unwrap();
    let before_wal = std::fs::read(&wal).unwrap();
    *core.cache.lock().unwrap() = Some(external);
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    core.clear_local_pairing_credentials(&paired.device_id, guard.directory(), None)
        .unwrap();
    assert_eq!(
        std::fs::read(&path).unwrap(),
        before_db,
        "closing the last SQLite handle changed the external DB"
    );
    assert_eq!(
        std::fs::read(&wal).unwrap(),
        before_wal,
        "closing the last SQLite handle changed the external WAL"
    );
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[test]
fn sqlite_readonly_fd_remains_bound_after_path_replacement() {
    use std::os::fd::AsRawFd;
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("main.sqlite3");
    let old = dir.path().join("old.sqlite3");
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE fixture(value TEXT); INSERT INTO fixture VALUES ('original');",
            )
            .unwrap();
    }
    let file = std::fs::File::open(&path).unwrap();
    std::fs::rename(&path, &old).unwrap();
    {
        let connection = rusqlite::Connection::open(&path).unwrap();
        connection
            .execute_batch(
                "CREATE TABLE fixture(value TEXT); INSERT INTO fixture VALUES ('replacement');",
            )
            .unwrap();
    }
    #[cfg(any(target_os = "macos", target_os = "ios"))]
    let fdpath = format!("/dev/fd/{}", file.as_raw_fd());
    #[cfg(not(any(target_os = "macos", target_os = "ios")))]
    let fdpath = format!("/proc/self/fd/{}", file.as_raw_fd());
    let connection =
        rusqlite::Connection::open_with_flags(fdpath, rusqlite::OpenFlags::SQLITE_OPEN_READ_ONLY)
            .unwrap();
    let value: String = connection
        .query_row("SELECT value FROM fixture", [], |row| row.get(0))
        .unwrap();
    assert_eq!(value, "original");
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn readonly_revocation_snapshot_rejects_profile_after_replacement() {
    use std::os::unix::fs::symlink;
    let access = FakeAccess::start().await;
    let parent = tempfile::tempdir().unwrap();
    let original = parent.path().join("profile");
    let moved = parent.path().join("moved");
    let outside = tempfile::tempdir().unwrap();
    let (core, _) = core(&original);
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    let foreign_path = outside.path().join("cache.sqlite3");
    {
        let foreign = crate::cache::Cache::open(&foreign_path, [0u8; 32]).unwrap();
        foreign
            .put_command(
                "foreign-request",
                "foreign-command",
                OnlineStatus::Unknown,
                None,
            )
            .unwrap();
    }
    let original_foreign = std::fs::read(&foreign_path).unwrap();
    let cache = core.cache().unwrap();
    let guard = crate::security::device::ProfileLock::acquire_admission_waiting(&original).unwrap();
    std::fs::rename(&original, &moved).unwrap();
    symlink(outside.path(), &original).unwrap();
    assert!(cache
        .pending_commands_from_existing(guard.directory(), &original)
        .is_err());
    assert!(std::fs::read(&foreign_path).unwrap() == original_foreign);
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn readonly_revocation_snapshot_rejects_wal_or_journal() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    assert!(cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .is_ok());
    for name in [
        "cache.sqlite3-journal",
        "cache.sqlite3-wal",
        "cache.sqlite3-shm",
    ] {
        let path = dir.path().join(name);
        std::fs::write(&path, b"fixture").unwrap();
        assert!(cache
            .pending_commands_from_existing(guard.directory(), dir.path())
            .is_err());
        std::fs::remove_file(path).unwrap();
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn readonly_revocation_snapshot_fails_closed_while_writer_holds_transaction() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let writer = rusqlite::Connection::open(dir.path().join("cache.sqlite3")).unwrap();
    writer.execute_batch("BEGIN EXCLUSIVE; INSERT INTO commands(request_id,command_id,status,updated_at_unix_ms) VALUES ('fixture','fixture','unknown',1);").unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    assert!(cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .is_err());
    writer.execute_batch("ROLLBACK").unwrap();
    assert!(cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .is_ok());
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn readonly_snapshot_reserves_database_against_concurrent_commit() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let snapshot = cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .unwrap();
    let writer = rusqlite::Connection::open(dir.path().join("cache.sqlite3")).unwrap();
    writer
        .busy_timeout(std::time::Duration::from_millis(50))
        .unwrap();
    assert!(writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO commands(request_id,command_id,status,updated_at_unix_ms) VALUES ('fixture','fixture','unknown',1); COMMIT;").is_err());
    let _ = writer.execute_batch("ROLLBACK");
    drop(snapshot);
    writer.execute_batch("BEGIN IMMEDIATE; INSERT INTO commands(request_id,command_id,status,updated_at_unix_ms) VALUES ('fixture','fixture','unknown',1); COMMIT;").unwrap();
}

#[tokio::test]
async fn revocation_outcome_always_exposes_retention_state() {
    for make_cache in [false, true] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, _) = core(dir.path());
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        if make_cache {
            core.pending_commands().unwrap();
        }
        let outcome = core.revoke().await.unwrap();
        assert_eq!(outcome.device_id, paired.device_id);
        assert_eq!(
            outcome.retention,
            if make_cache {
                RevocationRetention::Recorded
            } else {
                RevocationRetention::Unverified
            }
        );
    }
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn cleanup_rejects_replaced_snapshot_database_before_unlink() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let snapshot = cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .unwrap();
    std::fs::rename(
        dir.path().join("cache.sqlite3"),
        dir.path().join("original.sqlite3"),
    )
    .unwrap();
    std::fs::write(dir.path().join("cache.sqlite3"), b"replacement").unwrap();
    assert!(core
        .clear_local_pairing_credentials(&paired.device_id, guard.directory(), Some(&snapshot))
        .is_err());
    assert_eq!(
        std::fs::read(dir.path().join("cache.sqlite3")).unwrap(),
        b"replacement"
    );
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn cleanup_reports_snapshot_database_with_remaining_hardlink() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let snapshot = cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .unwrap();
    std::fs::hard_link(
        dir.path().join("cache.sqlite3"),
        dir.path().join("additional-link"),
    )
    .unwrap();
    assert!(core
        .clear_local_pairing_credentials(&paired.device_id, guard.directory(), Some(&snapshot))
        .is_err());
    assert!(dir.path().join("additional-link").exists());
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn pinned_snapshot_keeps_lock_across_name_check_and_other_connection_close() {
    use std::process::Command;
    fn external_writer_is_blocked(path: &std::path::Path) -> bool {
        let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=0.1)
try:
 c.execute('BEGIN IMMEDIATE')
 c.execute("INSERT INTO commands(request_id,command_id,status,updated_at_unix_ms) VALUES ('external','external','unknown',1)")
 c.commit()
 sys.exit(1)
except sqlite3.OperationalError as e:
 sys.exit(0 if 'locked' in str(e).lower() else 2)
"#;
        Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(path)
            .status()
            .unwrap()
            .success()
    }
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    let snapshot = cache
        .pending_commands_from_existing(guard.directory(), dir.path())
        .unwrap();
    let path = dir.path().join("cache.sqlite3");
    assert!(external_writer_is_blocked(&path));
    assert!(snapshot.matches_name(guard.directory()));
    assert!(external_writer_is_blocked(&path));
    drop(core.cache.lock().unwrap().take());
    assert!(external_writer_is_blocked(&path));
    drop(snapshot);
}

#[tokio::test]
async fn conflict_reopen_retries_secrets_even_when_configuration_is_unreadable() {
    use crate::api::{MemorySecretStore, SecretError, SecretStore};
    use std::sync::{Arc, Mutex};
    #[derive(Default)]
    struct FaultStore {
        inner: MemorySecretStore,
        failed: Mutex<Option<String>>,
    }
    impl SecretStore for FaultStore {
        fn load(&self, key: &str) -> Result<Option<Vec<u8>>, SecretError> {
            self.inner.load(key)
        }
        fn save(&self, key: &str, value: &[u8]) -> Result<(), SecretError> {
            self.inner.save(key, value)
        }
        fn delete(&self, key: &str) -> Result<(), SecretError> {
            if self.failed.lock().unwrap().as_deref() == Some(key) {
                Err(SecretError::Failed)
            } else {
                self.inner.delete(key)
            }
        }
    }
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let store = Arc::new(FaultStore::default());
    let core = Core::new(CoreOptions {
        data_dir: dir.path().into(),
        secrets: store.clone(),
    })
    .unwrap();
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let token = crate::security::keys::device_token(&paired.device_id);
    *store.failed.lock().unwrap() = Some(token.clone());
    let marker = format!("pending:revoke:{}", "a".repeat(32));
    super::revoked_commands::write_marker(dir.path(), &marker).unwrap();
    std::fs::remove_file(dir.path().join("config.json")).unwrap();
    std::fs::create_dir(dir.path().join("config.json")).unwrap();
    assert!(core
        .clear_local_pairing_inner(&paired.device_id, false, Some(&marker))
        .is_err());
    assert!(store.load(&token).unwrap().is_some());
    assert!(core.revocation_cleanup_requires_inspection().unwrap());
    *store.failed.lock().unwrap() = None;
    let error = Core::new(core.options.clone()).err().unwrap();
    assert!(error.to_string().contains("manual inspection"));
    assert!(store.load(&token).unwrap().is_none());
    assert!(dir.path().join("config.json").is_dir());
}

#[tokio::test]
async fn confirmed_recovery_with_unreadable_config_clears_secrets_for_every_phase() {
    for phase in [
        "confirmed",
        "confirmed-saved",
        "confirmed-lost",
        "confirmed-conflict",
    ] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, secrets) = core(dir.path());
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        super::revoked_commands::write_marker(dir.path(), phase).unwrap();
        std::fs::remove_file(dir.path().join("config.json")).unwrap();
        std::fs::create_dir(dir.path().join("config.json")).unwrap();
        let options = core.options.clone();
        drop(core);
        let error = Core::new(options).err().unwrap();
        assert!(error.to_string().contains("manual inspection"));
        for key in [
            crate::security::keys::device_token(&paired.device_id),
            crate::security::keys::cache_key(&paired.device_id),
            crate::security::keys::diagnostic_salt(&paired.device_id),
        ] {
            assert!(secrets.load(&key).unwrap().is_none());
        }
        assert!(dir.path().join("config.json").is_dir());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn transient_external_writer_commit_or_rollback_preserves_identity() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    for commit in [false, true] {
        let access = FakeAccess::start().await;
        let dir = tempfile::tempdir().unwrap();
        let (core, secrets) = core(dir.path());
        let paired = core
            .pair(&access.pairing_uri(), |_| PairingDecision::approve())
            .await
            .unwrap();
        access.host.lock().unwrap().drop_command_receipts = true;
        assert!(core
            .send_message(&key("host-1", "session-1"), "fixture")
            .await
            .is_err());
        let identity = core.pending_commands().unwrap()[0].request_id.clone();
        assert!(core.cache().unwrap().has_revocation_provenance());
        let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
action=sys.stdin.readline().strip()
c.commit() if action=='commit' else c.rollback()
c.close()
"#;
        let mut writer = Command::new("python3")
            .arg("-u")
            .arg("-c")
            .arg(script)
            .arg(dir.path().join("cache.sqlite3"))
            .stdin(Stdio::piped())
            .stdout(Stdio::piped())
            .stderr(Stdio::null())
            .spawn()
            .unwrap();
        let mut reader = BufReader::new(writer.stdout.take().unwrap());
        let mut ready = String::new();
        reader.read_line(&mut ready).unwrap();
        assert_eq!(ready.trim(), "ready");
        let worker = core.clone();
        let task = tokio::spawn(async move { worker.revoke().await });
        // Poll instead of sleeping a fixed 150 ms so slow instrumented builds
        // (such as cargo-llvm-cov) always observe the cleared secrets while
        // the external SQLite writer still blocks cache deletion.
        let wait_deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        while secrets
            .load(&crate::security::keys::device_token(&paired.device_id))
            .unwrap()
            .is_some()
            || secrets
                .load(&crate::security::keys::cache_key(&paired.device_id))
                .unwrap()
                .is_some()
        {
            assert!(
                tokio::time::Instant::now() < wait_deadline,
                "revoke did not clear device secrets while writer held SQLite lock"
            );
            assert!(!task.is_finished());
            tokio::time::sleep(Duration::from_millis(25)).await;
        }
        assert!(!task.is_finished());
        assert!(dir.path().join("cache.sqlite3").exists());
        assert!(matches!(
            core.pending_commands(),
            Err(CoreError::RevokedRetentionUnverified)
        ));
        assert!(core.revoked_identity_retention_unverified().unwrap());
        assert!(secrets
            .load(&crate::security::keys::cache_key(&paired.device_id))
            .unwrap()
            .is_none());
        writer
            .stdin
            .take()
            .unwrap()
            .write_all(if commit { b"commit\n" } else { b"rollback\n" })
            .unwrap();
        assert!(writer.wait().unwrap().success());
        let outcome = tokio::time::timeout(Duration::from_secs(15), task)
            .await
            .unwrap()
            .unwrap()
            .unwrap();
        assert_eq!(outcome.retention, RevocationRetention::Recorded);
        assert!(!core.revoked_identity_retention_unverified().unwrap());
        assert_eq!(core.unconfirmed_revoked_commands().unwrap(), vec![identity]);
        assert!(!dir.path().join("cache.sqlite3").exists());
    }
}

#[cfg(unix)]
#[tokio::test]
async fn cancelling_wait_then_new_process_reports_unverified_without_old_connection() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
sys.stdin.readline()
c.rollback()
c.close()
"#;
    let mut writer = Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(script)
        .arg(dir.path().join("cache.sqlite3"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(writer.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    let worker = core.clone();
    let task = tokio::spawn(async move { worker.revoke().await });
    // The worker must clear secrets while the database write stays blocked.
    // Poll instead of sleeping a fixed interval: a loaded CI runner may not
    // schedule the spawned task within the old 150 ms window.
    let deadline = std::time::Instant::now() + Duration::from_secs(5);
    loop {
        let token = secrets
            .load(&crate::security::keys::device_token(&paired.device_id))
            .unwrap();
        let key = secrets
            .load(&crate::security::keys::cache_key(&paired.device_id))
            .unwrap();
        if token.is_none() && key.is_none() {
            break;
        }
        assert!(
            !task.is_finished(),
            "revocation finished against a locked database"
        );
        assert!(
            std::time::Instant::now() < deadline,
            "revocation did not clear secrets"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!task.is_finished());
    task.abort();
    assert!(task.await.unwrap_err().is_cancelled());
    assert!(dir.path().join("cache.sqlite3").exists());
    assert!(super::revoked_commands::marker(dir.path())
        .unwrap()
        .unwrap()
        .starts_with("confirmed:"));
    let error = Core::new(core.options.clone()).err().unwrap();
    assert!(error.to_string().contains("unable to verify"));
    assert!(!dir.path().join("cache.sqlite3").exists());
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    let _ = writer.wait();
    let reopened = Core::new(core.options.clone()).unwrap();
    assert!(!reopened.is_paired());
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
    assert!(reopened.unconfirmed_revoked_commands().unwrap().is_empty());
    assert!(!dir.path().join("cache.sqlite3").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn transient_writer_deadline_clears_credentials_and_reports_unverified() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
sys.stdin.readline()
c.rollback()
c.close()
"#;
    let mut writer = Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(script)
        .arg(dir.path().join("cache.sqlite3"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(writer.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    let marker = format!("pending:revoke:{}", "a".repeat(32));
    super::revoked_commands::write_marker(dir.path(), &marker).unwrap();
    let result = core
        .clear_local_pairing_async_with_timeout(
            &paired.device_id,
            &marker,
            Duration::from_millis(150),
        )
        .await;
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    let _ = writer.wait();
    let error = result.unwrap_err();
    assert!(error.to_string().contains("unable to verify"));
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(core.revoked_identity_retention_unverified().unwrap());
    assert!(!dir.path().join("cache.sqlite3").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn restart_with_active_writer_and_no_connection_reports_unverified() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
sys.stdin.readline()
c.rollback()
c.close()
"#;
    let mut writer = Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(script)
        .arg(dir.path().join("cache.sqlite3"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(writer.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    super::revoked_commands::write_marker(dir.path(), "confirmed").unwrap();
    let error = Core::new(core.options.clone()).err().unwrap();
    assert!(error.to_string().contains("unable to verify"));
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(!dir.path().join("cache.sqlite3").exists());
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    let _ = writer.wait();
    let reopened = Core::new(core.options.clone()).unwrap();
    assert!(!reopened.is_paired());
    assert!(reopened.revoked_identity_retention_unverified().unwrap());
    assert!(reopened.unconfirmed_revoked_commands().unwrap().is_empty());
    assert!(!dir.path().join("cache.sqlite3").exists());
}

#[cfg(any(
    target_os = "macos",
    target_os = "ios",
    target_os = "linux",
    target_os = "android"
))]
#[tokio::test]
async fn busy_snapshot_must_not_release_existing_sqlite_process_lock() {
    use std::process::Command;
    fn outside_writer_blocked(path: &std::path::Path) -> bool {
        let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=0.1)
try:
 c.execute('BEGIN IMMEDIATE')
 c.execute("INSERT INTO commands(request_id,command_id,status,updated_at_unix_ms) VALUES ('outside','outside','unknown',1)")
 c.rollback()
 sys.exit(1)
except sqlite3.OperationalError as e:
 sys.exit(0 if 'locked' in str(e).lower() else 2)
"#;
        Command::new("python3")
            .arg("-c")
            .arg(script)
            .arg(path)
            .status()
            .unwrap()
            .success()
    }
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    core.cache()
        .unwrap()
        .put_command("fixture", "fixture", OnlineStatus::Unknown, None)
        .unwrap();
    let path = dir.path().join("cache.sqlite3");
    let writer = rusqlite::Connection::open(&path).unwrap();
    writer
        .execute_batch(
            "BEGIN IMMEDIATE; UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1;",
        )
        .unwrap();
    let cache = core.cache().unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    assert!(outside_writer_blocked(&path));
    assert!(matches!(
        cache.pending_commands_from_existing(guard.directory(), dir.path()),
        Err(crate::cache::CacheError::Busy)
    ));
    assert!(outside_writer_blocked(&path));
    writer.execute_batch("ROLLBACK").unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_core_revocation_initializes_and_reuses_existing_cache_connection() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let identity = core.pending_commands().unwrap()[0].request_id.clone();
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    assert!(reopened.cache.lock().unwrap().is_none());
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    assert!(reopened.try_prepare_revocation_cache(guard.directory()));
    let existing = reopened.cache.lock().unwrap().clone().unwrap();
    let connection_id = existing.sqlite_connection_identity();
    drop(guard);
    let outcome = reopened.revoke().await.unwrap();
    assert_eq!(existing.sqlite_connection_identity(), connection_id);
    assert_eq!(outcome.retention, RevocationRetention::Recorded);
    assert_eq!(
        reopened.unconfirmed_revoked_commands().unwrap(),
        vec![identity]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_revocation_rejects_group_writable_profile_provenance() {
    use std::os::unix::fs::PermissionsExt;
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    assert_eq!(core.pending_commands().unwrap().len(), 1);
    let options = core.options.clone();
    drop(core);
    std::fs::set_permissions(dir.path(), std::fs::Permissions::from_mode(0o770)).unwrap();
    let reopened = Core::new(options).unwrap();
    let outcome = reopened.revoke().await.unwrap();
    assert_eq!(outcome.device_id, paired.device_id);
    assert_eq!(outcome.retention, RevocationRetention::Unverified);
    assert!(reopened.unconfirmed_revoked_commands().unwrap().is_empty());
    assert!(!dir.path().join("cache.sqlite3").exists());
}

#[cfg(unix)]
#[tokio::test]
async fn revoke_preflight_does_not_block_executor_on_cache_mutex() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let slot = core.cache.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _held = slot.lock().unwrap();
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    ready_rx.recv().unwrap();
    let worker = core.clone();
    let task = tokio::spawn(async move { worker.revoke().await });
    tokio::time::sleep(Duration::from_millis(100)).await;
    assert!(!task.is_finished());
    release_tx.send(()).unwrap();
    holder.join().unwrap();
    let result = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(result.retention, RevocationRetention::Recorded);
}

#[cfg(unix)]
#[tokio::test]
async fn cache_initialization_cannot_create_key_while_admission_guard_is_held() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let key = crate::security::keys::cache_key(&paired.device_id);
    secrets.delete(&key).unwrap();
    let guard =
        crate::security::device::ProfileLock::acquire_admission_waiting(dir.path()).unwrap();
    assert!(matches!(
        core.pending_commands(),
        Err(CoreError::Unavailable(_))
    ));
    assert!(secrets.load(&key).unwrap().is_none());
    drop(guard);
}

#[cfg(unix)]
#[tokio::test]
async fn waiting_marker_failure_with_busy_cache_does_not_await_or_leave_credentials() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, secrets) = core(dir.path());
    let paired = core
        .pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.pending_commands().unwrap();
    let marker = format!("pending:revoke:{}", "a".repeat(32));
    super::revoked_commands::write_marker(dir.path(), &marker).unwrap();
    core.fail_waiting_marker.store(true, Ordering::SeqCst);
    let slot = core.cache.clone();
    let (ready_tx, ready_rx) = std::sync::mpsc::channel();
    let (release_tx, release_rx) = std::sync::mpsc::channel();
    let holder = std::thread::spawn(move || {
        let _held = slot.lock().unwrap();
        ready_tx.send(()).unwrap();
        release_rx.recv().unwrap();
    });
    ready_rx.recv().unwrap();
    let result = tokio::time::timeout(
        Duration::from_millis(300),
        core.clear_local_pairing_async_with_timeout(
            &paired.device_id,
            &marker,
            Duration::from_secs(5),
        ),
    )
    .await;
    assert!(
        result.is_ok(),
        "marker failure must not wait for a cache slot"
    );
    assert!(result.unwrap().is_err());
    assert!(secrets
        .load(&crate::security::keys::device_token(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(secrets
        .load(&crate::security::keys::cache_key(&paired.device_id))
        .unwrap()
        .is_none());
    assert!(super::revoked_commands::marker(dir.path())
        .unwrap()
        .unwrap()
        .ends_with(":conflict"));
    release_tx.send(()).unwrap();
    holder.join().unwrap();
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_core_revocation_automatically_initializes_existing_pending_cache() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let identity = core.pending_commands().unwrap()[0].request_id.clone();
    let options = core.options.clone();
    drop(core);
    let reopened = Core::new(options).unwrap();
    assert!(reopened.cache.lock().unwrap().is_none());
    let outcome = reopened.revoke().await.unwrap();
    assert_eq!(outcome.retention, RevocationRetention::Recorded);
    assert_eq!(
        reopened.unconfirmed_revoked_commands().unwrap(),
        vec![identity]
    );
}

#[cfg(unix)]
#[tokio::test]
async fn fresh_core_revocation_waits_for_transient_writer_and_preserves_identity() {
    use std::io::{BufRead, BufReader, Write};
    use std::process::{Command, Stdio};
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let identity = core.pending_commands().unwrap()[0].request_id.clone();
    let options = core.options.clone();
    drop(core);
    let script = r#"import sqlite3,sys
c=sqlite3.connect(sys.argv[1],timeout=1)
c.execute('BEGIN IMMEDIATE')
c.execute('UPDATE commands SET updated_at_unix_ms=updated_at_unix_ms+1')
print('ready',flush=True)
sys.stdin.readline()
c.rollback()
c.close()
"#;
    let mut writer = Command::new("python3")
        .arg("-u")
        .arg("-c")
        .arg(script)
        .arg(dir.path().join("cache.sqlite3"))
        .stdin(Stdio::piped())
        .stdout(Stdio::piped())
        .stderr(Stdio::null())
        .spawn()
        .unwrap();
    let mut reader = BufReader::new(writer.stdout.take().unwrap());
    let mut ready = String::new();
    reader.read_line(&mut ready).unwrap();
    assert_eq!(ready.trim(), "ready");
    let reopened = Core::new(options).unwrap();
    let worker = reopened.clone();
    let task = tokio::spawn(async move { worker.revoke().await });
    tokio::time::sleep(Duration::from_millis(150)).await;
    assert!(!task.is_finished());
    writer
        .stdin
        .take()
        .unwrap()
        .write_all(b"release\n")
        .unwrap();
    assert!(writer.wait().unwrap().success());
    let outcome = tokio::time::timeout(Duration::from_secs(5), task)
        .await
        .unwrap()
        .unwrap()
        .unwrap();
    assert_eq!(outcome.retention, RevocationRetention::Recorded);
    assert_eq!(
        reopened.unconfirmed_revoked_commands().unwrap(),
        vec![identity]
    );
}

#[tokio::test]
async fn recovery_after_the_access_request_row_expires_uses_the_host_journal() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    access.host.lock().unwrap().drop_command_receipts = false;
    // Access now answers 410 expired for the control-plane row (a long wait or
    // cleanup), but the Host journal still has the executed command.
    access.host.lock().unwrap().expire_request_id = Some(pending[0].request_id.clone());
    let recovered = core
        .recover_pending_command(&pending[0].request_id)
        .await
        .expect("an expired Access row must not discard the Host journal result");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert_eq!(recovered.message_id.as_deref(), Some("message-1"));
    assert!(core.pending_commands().unwrap().is_empty());
}

#[tokio::test]
async fn a_quota_blocked_submission_fails_typed_without_a_retry_or_a_pending_command() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    core.save_draft("host-1", "session-1", "keep this draft")
        .unwrap();
    access.host.lock().unwrap().quota_block_retry_after_ms = Some(60_000);

    let error = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .expect_err("a quota block must fail the submission");

    assert!(
        matches!(
            error,
            CoreError::QuotaExhausted {
                retry_after_ms: Some(60_000),
                ..
            }
        ),
        "got {error:?}"
    );
    assert!(
        !error.device_authorization_lost(),
        "quota is not revocation"
    );
    {
        let host = access.host.lock().unwrap();
        assert_eq!(
            host.quota_blocked_frames, 1,
            "a quota block is never auto-retried"
        );
        assert_eq!(host.commands_seen, 0);
    }
    assert!(
        core.pending_commands().unwrap().is_empty(),
        "a command Access refused before storing it is not recoverable work"
    );
    assert_eq!(
        core.load_draft("host-1", "session-1").unwrap().as_deref(),
        Some("keep this draft")
    );

    // The block lifts: the same Core submits normally and the pairing is intact.
    access.host.lock().unwrap().quota_block_retry_after_ms = None;
    let handle = core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .expect("send after the quota block lifts");
    assert_eq!(handle.status, OnlineStatus::Succeeded);
}

#[tokio::test]
async fn a_quota_blocked_recovery_read_backs_off_without_entering_revocation() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core.use_ws_queries();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    access.host.lock().unwrap().drop_command_receipts = false;

    // The authoritative read is quota blocked: a typed, retryable answer that
    // keeps the pairing, the pending command and the Device authorization.
    access.host.lock().unwrap().quota_block_retry_after_ms = Some(30_000);
    let error = core
        .recover_pending_command(&pending[0].request_id)
        .await
        .expect_err("a quota-blocked read cannot confirm the command");
    assert!(
        matches!(
            error,
            CoreError::QuotaExhausted {
                retry_after_ms: Some(30_000),
                ..
            }
        ),
        "got {error:?}"
    );
    assert!(!error.device_authorization_lost());
    assert!(!core.runtime.is_revoked(), "quota must never revoke");
    assert_eq!(core.pending_commands().unwrap().len(), 1);

    // After the block lifts the same pending command recovers normally.
    access.host.lock().unwrap().quota_block_retry_after_ms = None;
    let recovered = core
        .recover_pending_command(&pending[0].request_id)
        .await
        .expect("recover after the quota block lifts");
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert!(core.pending_commands().unwrap().is_empty());
}

// A pending command keeps the pinned Host identity seen at submission. Config
// validation accepts uppercase hex pins while pairing writes the transcript's
// canonical lowercase fingerprint, so a case-only change for the same Host
// must not turn recovery into "different confirmed Host identity".
#[tokio::test]
async fn pending_command_recovery_accepts_a_normalized_host_pin() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let canonical = core.current_config().unwrap().host_fingerprint.unwrap();
    let uppercase = canonical.to_ascii_uppercase();
    let mut config = core.current_config().unwrap();
    config.host_fingerprint = Some(uppercase.clone());
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);

    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(core
        .send_message(&key("host-1", "session-1"), "fixture")
        .await
        .is_err());
    let pending = core.pending_commands().unwrap();
    assert_eq!(pending.len(), 1);
    assert_eq!(pending[0].host_fingerprint, uppercase);
    access.host.lock().unwrap().drop_command_receipts = false;

    // The same Host identity is now stored in canonical lowercase (for example
    // after a fresh pairing/config refresh).
    let mut config = core.current_config().unwrap();
    config.host_fingerprint = Some(canonical);
    core.config_store().save(&config).unwrap();
    *core.config.write().unwrap() = Some(config);

    let recovered = core
        .recover_pending_command(&pending[0].request_id)
        .await
        .unwrap();
    assert_eq!(recovered.request_id, pending[0].request_id);
    assert_eq!(recovered.command_id, pending[0].command_id);
    assert_eq!(recovered.status, OnlineStatus::Succeeded);
    assert!(core.pending_commands().unwrap().is_empty());
}

/// Retryable transport or query failures during a recovery-first probe are not
/// proof that the Host never received the command. Only an explicit empty
/// journal answer is authoritative absence, so budget exhaustion must keep the
/// identity pending instead of reporting it as `NotFound`.
#[tokio::test]
async fn retryable_probe_failures_never_prove_command_absence() {
    let access = FakeAccess::start().await;
    let access_client =
        Arc::new(AccessClient::new(access.url(), Some("device-token".into())).unwrap());
    let runtime = crate::runtime::Runtime::new();
    let identity = crate::security::StaticIdentity::generate();
    let channel = crate::runtime::channel::ensure_channel(
        &runtime,
        &access_client,
        &identity,
        "host-1",
        "d-1",
        false,
        Some(&access.fingerprint()),
        Some("grant-1"),
    )
    .await
    .unwrap();
    let cache = Arc::new(Cache::open_in_memory([7u8; 32]).unwrap());
    let service = CommandService::new(access_client, cache);

    // Every Host journal probe fails with a retryable transport error.
    access.host.lock().unwrap().drop_query_responses = true;
    let outcome = service
        .recover_command_by_id_with_budget(
            Duration::from_millis(150),
            &crate::commands::RecoveryProbe {
                host_id: "host-1",
                device_id: "d-1",
                channel: &channel,
                request_id: "request-1",
                command_id: "command-1",
                wait_for_absent: false,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(&outcome, crate::commands::RecoveredCommand::Pending),
        "retryable probe failures must not become Host-proven absence: {outcome:?}"
    );

    // Only an explicit empty journal answer proves absence.
    access.host.lock().unwrap().drop_query_responses = false;
    let outcome = service
        .recover_command_by_id_with_budget(
            Duration::from_millis(150),
            &crate::commands::RecoveryProbe {
                host_id: "host-1",
                device_id: "d-1",
                channel: &channel,
                request_id: "request-2",
                command_id: "fresh-command",
                wait_for_absent: false,
            },
        )
        .await
        .unwrap();
    assert!(
        matches!(&outcome, crate::commands::RecoveredCommand::NotFound),
        "an explicit empty journal answer is authoritative absence: {outcome:?}"
    );
}

#[tokio::test]
async fn an_unexpected_command_result_payload_during_recovery_is_a_protocol_version_error() {
    let access = FakeAccess::start().await;
    let access_client =
        Arc::new(AccessClient::new(access.url(), Some("device-token".into())).unwrap());
    let runtime = crate::runtime::Runtime::new();
    let identity = crate::security::StaticIdentity::generate();
    let channel = crate::runtime::channel::ensure_channel(
        &runtime,
        &access_client,
        &identity,
        "host-1",
        "d-1",
        false,
        Some(&access.fingerprint()),
        Some("grant-1"),
    )
    .await
    .unwrap();
    let cache = Arc::new(Cache::open_in_memory([11u8; 32]).unwrap());
    let service = CommandService::new(access_client, cache);
    access.host.lock().unwrap().get_command_result_wrong_payload = true;
    let error = service
        .recover_command_by_id_with_budget(
            Duration::from_millis(120),
            &crate::commands::RecoveryProbe {
                host_id: "host-1",
                device_id: "d-1",
                channel: &channel,
                request_id: "request-1",
                command_id: "command-1",
                wait_for_absent: false,
            },
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "protocol_version_incompatible", "{error}");
    assert_eq!(error.exit_code(), 9);
    assert_eq!(error.action(), "upgrade");
}
