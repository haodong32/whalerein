//! Focused coverage for content-free facade helpers and configuration access.

use super::test_support::core;
use super::*;
use crate::api::instance::{ClientConfig, ClientService};
use crate::api::MemorySecretStore;
use serde::Deserialize;
use std::sync::Arc;
use whalerein_proto::request_payload::Payload;

#[test]
fn query_payload_names_are_stable_and_content_free() {
    let cases: Vec<(Payload, &str)> = vec![
        (Payload::ListSessions(Default::default()), "list_sessions"),
        (Payload::ListSources(Default::default()), "list_sources"),
        (
            Payload::GetRuntimeSnapshot(Default::default()),
            "get_runtime_snapshot",
        ),
        (Payload::GetSession(Default::default()), "get_session"),
        (Payload::GetApproval(Default::default()), "get_approval"),
        (
            Payload::GetCommandResult(Default::default()),
            "get_command_result",
        ),
        (Payload::SendMessage(Default::default()), "send_message"),
        (Payload::Interrupt(Default::default()), "interrupt"),
        (
            Payload::ResolveApproval(Default::default()),
            "resolve_approval",
        ),
        (Payload::Ping(Default::default()), "ping"),
        (Payload::ListApprovals(Default::default()), "list_approvals"),
        (Payload::ReadHistory(Default::default()), "read_history"),
        (Payload::WatchSession(Default::default()), "watch_session"),
        (Payload::CheckVersions(Default::default()), "check_versions"),
        (
            Payload::UnwatchSession(Default::default()),
            "unwatch_session",
        ),
        (
            Payload::ReadMessageReply(Default::default()),
            "read_message_reply",
        ),
        (
            Payload::GetHostCapabilities(Default::default()),
            "get_host_capabilities",
        ),
        (Payload::ListModels(Default::default()), "list_models"),
        (
            Payload::ReadSessionModel(Default::default()),
            "read_session_model",
        ),
        (
            Payload::SelectSessionModel(Default::default()),
            "select_session_model",
        ),
        (Payload::WaitSession(Default::default()), "wait_session"),
        (
            Payload::CancelSessionWait(Default::default()),
            "cancel_session_wait",
        ),
        (
            Payload::ReadWaitState(Default::default()),
            "read_wait_state",
        ),
        (Payload::CreateSession(Default::default()), "create_session"),
        (
            Payload::ReadPendingQueue(Default::default()),
            "read_pending_queue",
        ),
        (
            Payload::UpdatePendingQueue(Default::default()),
            "update_pending_queue",
        ),
        (Payload::ListQuestions(Default::default()), "list_questions"),
        (Payload::GetQuestion(Default::default()), "get_question"),
        (
            Payload::AnswerQuestion(Default::default()),
            "answer_question",
        ),
        (
            Payload::CancelQuestionAnswer(Default::default()),
            "cancel_question_answer",
        ),
        (Payload::ForkSession(Default::default()), "fork_session"),
        (
            Payload::OpenAttachment(Default::default()),
            "open_attachment",
        ),
    ];
    for (payload, expected) in cases {
        let request = RequestPayload {
            payload: Some(payload),
        };
        assert_eq!(Core::request_payload_name(&request), expected);
    }
    assert_eq!(
        Core::request_payload_name(&RequestPayload { payload: None }),
        "unspecified"
    );
}

#[test]
fn question_phases_map_to_the_wire_enum() {
    for (phase, wire) in [
        (
            QuestionPhase::Open,
            whalerein_proto::QuestionPhase::QuestionOpen,
        ),
        (
            QuestionPhase::Continued,
            whalerein_proto::QuestionPhase::QuestionContinued,
        ),
        (
            QuestionPhase::Settled,
            whalerein_proto::QuestionPhase::QuestionSettled,
        ),
        (
            QuestionPhase::ReplyQueued,
            whalerein_proto::QuestionPhase::QuestionReplyQueued,
        ),
    ] {
        assert_eq!(wire_question_phase(phase), wire as i32);
    }
}

#[derive(Deserialize)]
struct DigestVectors {
    cases: Vec<DigestVector>,
}

#[derive(Deserialize)]
struct DigestVector {
    name: String,
    fields: DigestFields,
    digest_hex: String,
}

#[derive(Deserialize)]
struct DigestFields {
    approval_id: String,
    session_id: String,
    tool_name: String,
    call_id: String,
    reason: String,
    review_action: String,
    review_target: String,
    review_impact: String,
    review_availability: String,
    version: i64,
    expires_at_unix_ms: i64,
}

#[test]
fn public_approval_digest_matches_the_v2_vectors() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let vectors: DigestVectors = serde_json::from_str(include_str!(
        "../../../../../proto/v1/approval_digest_v2_vectors.json"
    ))
    .unwrap();
    assert!(!vectors.cases.is_empty());
    for case in vectors.cases {
        let digest = core.approval_digest_v2_hex(
            &case.fields.approval_id,
            &case.fields.session_id,
            &case.fields.tool_name,
            &case.fields.call_id,
            &case.fields.reason,
            &case.fields.review_action,
            &case.fields.review_target,
            &case.fields.review_impact,
            &case.fields.review_availability,
            case.fields.version,
            case.fields.expires_at_unix_ms,
        );
        assert_eq!(digest, case.digest_hex, "{}", case.name);
    }
}

#[test]
fn bounded_approval_host_candidates_limit_disclosure() {
    let hosts: Vec<HostInfo> = (0..10)
        .map(|index| HostInfo {
            host_id: format!("{index}-{}", "h".repeat(80)),
            display_name: String::new(),
            agent_count: 0,
            connected_clients: 0,
            summary_observed_at_unix_ms: 0,
            summary_stale: true,
            online: true,
            protocol_version: whalerein_proto::PROTOCOL_VERSION,
            fingerprint: String::new(),
        })
        .collect();
    let shown = bounded_approval_host_candidates(&hosts);
    assert!(shown.ends_with(" and 2 more"));
    assert_eq!(shown.matches(", ").count(), 7);
    assert!(shown.starts_with(&format!("0-{}", "h".repeat(46))));
    assert!(!shown.contains(&"h".repeat(47)));
    let two = bounded_approval_host_candidates(&hosts[..2]);
    assert!(two.starts_with(&format!("0-{}", "h".repeat(46))));
    assert!(two.contains(&format!(", 1-{}", "h".repeat(46))));
}

#[test]
fn atomic_configuration_write_preserves_the_previous_document() {
    let dir = tempfile::tempdir().unwrap();
    let path = dir.path().join("client.toml");
    let first = b"schema = 1\n".to_vec();
    Core::write_config_atomically(&path, &first).unwrap();
    assert_eq!(std::fs::read(&path).unwrap(), first);

    let error = {
        crate::configuration::writer::FAULT.with(|fault| {
            fault.set(1);
            let result = Core::write_config_atomically(&path, b"schema = 2\n");
            fault.set(0);
            result
        })
    }
    .unwrap_err();
    assert!(matches!(&error, CoreError::Config(message) if message.contains("atomically")));
    assert_eq!(std::fs::read(&path).unwrap(), first);
}

#[test]
fn opened_instance_exposes_the_selected_configuration() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("state");
    std::fs::create_dir_all(&data_dir).unwrap();
    let config_path = dir.path().join("client.toml");
    let config = ClientConfig::new(ClientService::Standalone, &data_dir);
    Core::write_config(&config_path, &config).unwrap();
    Core::validate_client_config(&config_path, &config).unwrap();

    let core = Core::open(&config_path, Arc::new(MemorySecretStore::new())).unwrap();
    assert_eq!(
        core.config_path().canonicalize().unwrap(),
        config_path.canonicalize().unwrap()
    );
    assert_eq!(
        core.configured_data_dir().canonicalize().unwrap(),
        data_dir.canonicalize().unwrap()
    );
    assert_eq!(core.client_config(), &config);
    assert_eq!(core.service_label(), "Standalone");
    assert_eq!(core.instance_id().unwrap(), None);
    core.ensure_instance_state().unwrap();
    assert!(core.instance_id().unwrap().is_some());
    assert!(!config_path.with_extension("tmp").exists());

    assert!(!Core::create_config(&config_path, &config).unwrap());
    let fresh = dir.path().join("fresh.toml");
    assert!(Core::create_config(&fresh, &config).unwrap());
    assert!(!Core::create_config(&fresh, &config).unwrap());
}

#[test]
fn failed_diagnostics_are_reported_and_clearable() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert_eq!(core.cache_recovery_reason().unwrap(), None);
    core.save_failure("unavailable").unwrap();
    let failure = dir.path().join(crate::diagnostics::journal::FAILURE_FILE);
    assert!(failure.is_file());
    core.clear_diagnostics().unwrap();
    assert!(!failure.exists());
    // Clearing missing history is idempotent.
    core.clear_diagnostics().unwrap();

    // A directory where the record belongs is a real storage failure, not a
    // reason to claim the failure was recorded or removed.
    std::fs::create_dir(&failure).unwrap();
    assert!(matches!(
        core.save_failure("timeout"),
        Err(CoreError::Internal(_))
    ));
    assert!(matches!(
        core.clear_diagnostics(),
        Err(CoreError::Internal(_))
    ));
    std::fs::remove_dir(&failure).unwrap();
}

#[test]
fn cache_recovery_marker_is_plain_and_validated() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    let marker = dir.path().join("cache-recovery.json");
    std::fs::write(&marker, br#"{"reason":"corrupt"}"#).unwrap();
    assert_eq!(
        core.cache_recovery_reason().unwrap().as_deref(),
        Some("corrupt")
    );
    std::fs::write(&marker, br#"{"reason":7}"#).unwrap();
    assert_eq!(core.cache_recovery_reason().unwrap(), None);
    std::fs::write(&marker, b"{").unwrap();
    assert!(matches!(
        core.cache_recovery_reason(),
        Err(CoreError::Cache(message)) if message.contains("corrupt")
    ));
    std::fs::remove_file(&marker).unwrap();
    std::fs::create_dir(&marker).unwrap();
    assert!(matches!(
        core.cache_recovery_reason(),
        Err(CoreError::Cache(message)) if message.contains("unreadable")
    ));
    assert_eq!(
        core.cache_quarantine_path(),
        dir.path().join("cache.sqlite3.quarantine")
    );
}

#[test]
fn command_ids_are_unique_and_budget_is_configured() {
    let first = Core::new_command_id();
    let second = Core::new_command_id();
    assert_eq!(first.len(), 32);
    assert!(first.bytes().all(|byte| byte.is_ascii_hexdigit()));
    assert_ne!(first, second);
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert!(core.transport_budget().envelope_bytes > 0);
    assert!(!core.diagnostic_id().is_empty());
}
#[tokio::test]
async fn rotate_device_is_a_noop_when_the_configured_state_directory_is_gone() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn crate::api::SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets).unwrap();
    assert!(!core.options.data_dir.is_dir());
    core.rotate_device().await.unwrap();
}

#[tokio::test]
async fn a_fresh_profile_has_no_cloud_session_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert_eq!(core.current_cloud_session_id().unwrap(), None);
}

#[tokio::test]
async fn status_classifies_unpaired_standalone_and_signed_out_cloud_profiles() {
    let dir = tempfile::tempdir().unwrap();
    let config = dir.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn crate::api::SecretStore> = Arc::new(MemorySecretStore::new());
    let core = Core::open(&config, secrets).unwrap();
    let status = core.status().await.unwrap();
    assert!(matches!(
        status.account_state,
        crate::api::AccountState::NotApplicable
    ));
    assert!(matches!(
        status.device_access,
        crate::api::DeviceAccess::Unpaired
    ));

    let cloud_dir = tempfile::tempdir().unwrap();
    let config = cloud_dir.path().join("client.toml");
    Core::write_config(
        &config,
        &ClientConfig::new(ClientService::WhaleReinCloud, "instance"),
    )
    .unwrap();
    let secrets: Arc<dyn crate::api::SecretStore> = Arc::new(MemorySecretStore::new());
    let cloud = Core::open(&config, secrets).unwrap();
    let status = cloud.status().await.unwrap();
    assert!(matches!(
        status.account_state,
        crate::api::AccountState::SignedOut
    ));
    assert!(matches!(
        status.device_access,
        crate::api::DeviceAccess::SignInRequired
    ));
}
