//! Facade read paths that compose Host capabilities, sessions and questions.

use super::test_support::{core, key};
use super::*;
use crate::api::test_support::FakeAccess;
use crate::api::PairingDecision;

async fn paired(access: &FakeAccess, dir: &tempfile::TempDir) -> Core {
    access.host.lock().unwrap().routing_version = 1;
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    core
}

#[tokio::test]
async fn session_create_agents_requires_eligible_agents_and_capability() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;

    access.host.lock().unwrap().session_create_supported = false;
    assert!(core
        .session_create_agents("host-1")
        .await
        .unwrap()
        .is_empty());
    assert!(!core.session_create_supported("host-1").await.unwrap());

    access.host.lock().unwrap().session_create_supported = true;
    let agents = core.session_create_agents("host-1").await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "test-agent");
    assert!(core.session_create_supported("host-1").await.unwrap());

    access.host.lock().unwrap().list_sources_error = Some(whalerein_proto::ErrorCode::Unavailable);
    assert_eq!(
        core.session_create_agents("host-1")
            .await
            .unwrap_err()
            .code(),
        "unavailable"
    );
    assert!(core.session_create_supported("host-1").await.is_err());
}

/// #185 added `SourceCapabilities.session_create`; a pre-#185 Host in the
/// supported v1 window omits that additive field while still reporting create
/// support through `GetHostCapabilities`. Discovery must not hide creation.
#[tokio::test]
async fn session_create_agents_falls_back_to_host_capabilities_for_an_older_host() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    {
        let mut host = access.host.lock().unwrap();
        host.session_create_supported = true;
        host.omit_source_session_create = true;
    }

    let agents = core.session_create_agents("host-1").await.unwrap();
    assert_eq!(agents.len(), 1);
    assert_eq!(agents[0].agent_id, "test-agent");
    assert!(core.session_create_supported("host-1").await.unwrap());
}

#[tokio::test]
async fn list_session_models_resolves_the_session_agent() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    let catalog = core
        .list_session_models(&key("host-1", "session-1"))
        .await
        .unwrap();
    assert_eq!(
        catalog
            .default_selection
            .as_ref()
            .map(|choice| choice.model.as_str()),
        Some("model")
    );
    assert_eq!(
        access
            .host
            .lock()
            .unwrap()
            .last_list_models_instance
            .as_deref(),
        Some("test-agent")
    );
}

#[tokio::test]
async fn session_details_uses_the_authorized_cache_only_for_an_unavailable_host() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    assert!(!core.sessions("host-1").await.unwrap().sessions.is_empty());
    let session = key("host-1", "session-1");
    let (live, cached) = core.session_details(&session).await.unwrap();
    assert_eq!(live.session_id, "session-1");
    assert!(!cached);

    access.host.lock().unwrap().host_online = false;
    let (fallback, cached) = core.session_details(&session).await.unwrap();
    assert_eq!(fallback.session_id, "session-1");
    assert!(cached);
    access.host.lock().unwrap().host_online = true;

    access.host.lock().unwrap().fail_get_session_for =
        Some(("session-1".into(), whalerein_proto::ErrorCode::NotFound));
    assert_eq!(
        core.session_details(&session).await.unwrap_err().code(),
        "not_found"
    );
}

#[tokio::test]
async fn question_reads_expose_pages_and_batches() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    let session = key("host-1", "session-1");
    let page = core.read_questions(&session, "").await.unwrap();
    assert!(page.complete);
    assert_eq!(page.batches.len(), 1);
    assert_eq!(page.batches[0].batch_id, "batch-1");
    assert!(page.stamp.is_some());
    assert!(page.encoded_bytes > 0);

    let batch = core.read_question(&session, "batch-1").await.unwrap();
    assert_eq!(batch.session_id, "session-1");
    assert_eq!(batch.batch_id, "batch-1");
    assert!(!batch.questions.is_empty());
    assert_eq!(
        core.read_question(&session, "batch-missing")
            .await
            .unwrap_err()
            .code(),
        "not_found"
    );
}

#[tokio::test]
async fn interrupt_reports_each_terminal_status_without_claiming_success() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    let session = key("host-1", "session-1");
    for (status, code) in [
        (whalerein_proto::OnlineStatus::Unknown, "unknown"),
        (whalerein_proto::OnlineStatus::Failed, "internal"),
        (whalerein_proto::OnlineStatus::Rejected, "rejected"),
        (whalerein_proto::OnlineStatus::HostOffline, "host_offline"),
    ] {
        access.host.lock().unwrap().settled_command_status = status;
        let error = core.interrupt(&session).await.unwrap_err();
        assert_eq!(error.code(), code, "{status:?}");
    }
    access.host.lock().unwrap().settled_command_status = whalerein_proto::OnlineStatus::Succeeded;
    assert_eq!(
        core.interrupt(&session).await.unwrap().status,
        OnlineStatus::Succeeded
    );
}

#[tokio::test]
async fn platform_root_and_diagnostic_openers_share_configuration_validation() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("state");
    std::fs::create_dir_all(&data_dir).unwrap();
    let config_path = dir.path().join("client.toml");
    let config = ClientConfig::new(ClientService::Standalone, &data_dir);
    Core::write_config(&config_path, &config).unwrap();
    let secrets = Arc::new(crate::api::MemorySecretStore::new());
    let roots =
        Core::open_with_platform_roots(&config_path, secrets.clone(), Some(Vec::new())).unwrap();
    assert_eq!(roots.service_label(), "Standalone");
    let diagnostics = crate::diagnostics::journal::DiagnosticContext::new(Arc::new(
        crate::diagnostics::journal::CapturingSink(std::sync::Mutex::new(Vec::new())),
    ));
    let core =
        Core::open_with_diagnostics_and_platform_roots(&config_path, secrets, diagnostics, None)
            .unwrap();
    assert_eq!(
        core.config_path().canonicalize().unwrap(),
        config_path.canonicalize().unwrap()
    );
    let missing = dir.path().join("missing.toml");
    assert!(Core::open_with_platform_roots(
        &missing,
        Arc::new(crate::api::MemorySecretStore::new()),
        None
    )
    .is_err());
}

#[tokio::test]
async fn fresh_standalone_core_has_no_cloud_identity() {
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    assert_eq!(core.current_cloud_session_id().unwrap(), None);
    assert_eq!(core.service_label(), "Standalone");
    assert_eq!(core.instance_id().unwrap(), None);
}

#[tokio::test]
async fn session_listing_falls_back_to_the_authorized_cached_catalog() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let core = paired(&access, &dir).await;
    assert!(!core.sessions("host-1").await.unwrap().sessions.is_empty());
    core.list_sources("host-1").await.unwrap();
    access.host.lock().unwrap().host_online = false;
    let cached = core
        .sessions_for("host-1", Some("test-agent"))
        .await
        .unwrap();
    assert!(!cached.sessions.is_empty());
    assert_eq!(cached.source, "cache");
    assert!(!cached.complete);
    assert!(cached
        .sessions
        .iter()
        .all(|session| session.instance_id == "test-agent"));
}

#[tokio::test]
async fn instance_scoped_failure_paths_are_read_only() {
    let dir = tempfile::tempdir().unwrap();
    let data_dir = dir.path().join("missing-state");
    let config_path = dir.path().join("client.toml");
    let config = ClientConfig::new(ClientService::Standalone, &data_dir);
    Core::write_config(&config_path, &config).unwrap();
    let core = Core::open(&config_path, Arc::new(crate::api::MemorySecretStore::new())).unwrap();
    assert!(!core.configured_data_dir().exists());
    core.save_failure("unavailable").unwrap();
    assert!(!core.configured_data_dir().exists());
    let diagnostics = crate::diagnostics::journal::DiagnosticContext::new(Arc::new(
        crate::diagnostics::journal::CapturingSink(std::sync::Mutex::new(Vec::new())),
    ));
    let opened = Core::open_with_diagnostics(
        &config_path,
        Arc::new(crate::api::MemorySecretStore::new()),
        diagnostics,
    )
    .unwrap();
    assert_eq!(opened.service_label(), "Standalone");
}

#[tokio::test]
async fn a_revoked_access_grant_settles_to_a_revoked_device() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.revoked = true;
    }
    let error = core.list_hosts().await.unwrap_err();
    assert!(
        matches!(
            error,
            CoreError::Revoked | CoreError::RevokedRetentionUnverified
        ),
        "{error:?}"
    );
    assert_eq!(
        core.local_revocation_state().unwrap(),
        Some("revocation_pending")
    );
}

#[tokio::test]
async fn revoke_deletes_the_grant_and_clears_the_local_pairing() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    let outcome = core.revoke().await.unwrap();
    assert!(!outcome.device_id.is_empty());
    assert!(!core.is_paired());
}

#[tokio::test]
async fn revoke_finishes_cleanup_when_access_already_dropped_the_grant() {
    let access = FakeAccess::start().await;
    let dir = tempfile::tempdir().unwrap();
    let (core, _) = core(dir.path());
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    access.host.lock().unwrap().revoked = true;
    let error = core.revoke().await.unwrap_err();
    assert!(matches!(
        error,
        CoreError::Revoked | CoreError::RevokedRetentionUnverified
    ));
    assert!(!core.is_paired());
}
