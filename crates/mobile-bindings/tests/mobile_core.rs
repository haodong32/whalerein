//! Behavioral tests for the exported controller contract.
//!
//! The pairing-backed cases use Core's deterministic loopback fake Access and
//! Host fixtures. They exercise the real binding, Core facade and cache without
//! external services. Every controller is opened through
//! `MobileAppController::open`, the same entry point the apps use.

use std::path::Path;
use std::time::{Duration, Instant};

use whalerein_core::api::test_support::{FakeAccess, FakeAttachmentObject};
use whalerein_core::api::{ClientConfig, ClientService, Core};
use whalerein_core::app_state::{
    AppAction, AttachmentTransfer, ErrorCode, PairingSnapshot, SessionRef as AppSessionRef,
    StoreScope, StoreSnapshot, TransferState,
};
use whalerein_mobile::{android_redirect_uri, MemorySecretStore, MobileAppController};

fn shell_of(controller: &MobileAppController) -> whalerein_core::app_state::ShellSnapshot {
    match controller.snapshot(StoreScope::Shell) {
        StoreSnapshot::Shell(shell) => shell,
        other => panic!("unexpected snapshot {other:?}"),
    }
}

fn diagnostics_of(
    controller: &MobileAppController,
) -> whalerein_core::app_state::DiagnosticsSnapshot {
    match controller.snapshot(StoreScope::Diagnostics) {
        StoreSnapshot::Diagnostics(snapshot) => snapshot,
        other => panic!("unexpected snapshot {other:?}"),
    }
}

fn attachments_of(
    controller: &MobileAppController,
) -> whalerein_core::app_state::AttachmentsSnapshot {
    match controller.snapshot(StoreScope::Attachments) {
        StoreSnapshot::Attachments(snapshot) => snapshot,
        other => panic!("unexpected snapshot {other:?}"),
    }
}

fn write_config(dir: &std::path::Path) -> String {
    let config = dir.join("config.toml").to_string_lossy().into_owned();
    let client = ClientConfig::new(ClientService::Standalone, "instance");
    Core::write_config(Path::new(&config), &client).expect("write client config");
    config
}

fn new_controller(data_dir: &std::path::Path) -> std::sync::Arc<MobileAppController> {
    MobileAppController::open(write_config(data_dir), MemorySecretStore::new(), None, None)
        .expect("open controller")
}

fn pairing_of(controller: &MobileAppController) -> PairingSnapshot {
    shell_of(controller).pairing
}

/// Wait for one pairing projection on the controller's background runtime.
fn wait_pairing(
    controller: &MobileAppController,
    predicate: impl Fn(&PairingSnapshot) -> bool,
) -> PairingSnapshot {
    let deadline = Instant::now() + Duration::from_secs(30);
    loop {
        let snapshot = pairing_of(controller);
        if predicate(&snapshot) {
            return snapshot;
        }
        assert!(
            Instant::now() < deadline,
            "pairing did not settle before the deadline: {snapshot:?}"
        );
        std::thread::sleep(Duration::from_millis(10));
    }
}

fn prompt_of(controller: &MobileAppController) -> whalerein_core::app_state::AppPairingPrompt {
    wait_pairing(controller, |pairing| pairing.prompt.is_some())
        .prompt
        .expect("pending prompt")
}

fn outcome_of(controller: &MobileAppController) -> whalerein_core::app_state::AppPairingOutcome {
    wait_pairing(controller, |pairing| pairing.outcome.is_some())
        .outcome
        .expect("terminal outcome")
}

#[test]
fn android_redirect_uri_tracks_the_cloud_environment() {
    assert_eq!(
        android_redirect_uri("local".into()),
        "https://app.whalerein.test/client/android/callback"
    );
    assert_eq!(
        android_redirect_uri("staging".into()),
        "https://app.staging.whalerein.com/client/android/callback"
    );
    assert_eq!(
        android_redirect_uri("production".into()),
        "https://app.whalerein.com/client/android/callback"
    );
}

#[test]
fn unpaired_local_reads_are_typed_errors_not_panics() {
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    assert_eq!(
        controller
            .dispatch(AppAction::LoadCachedMessageCount {
                session: AppSessionRef::new("host-1", "session-1"),
            })
            .unwrap_err()
            .app_error()
            .code,
        ErrorCode::NotPaired
    );
    let _ = controller.dispatch(AppAction::RefreshShell);
    assert!(shell_of(&controller).hosts.is_empty());
    assert_eq!(
        controller
            .read_draft("host-1".into(), "session-1".into())
            .unwrap_err()
            .app_error()
            .code,
        ErrorCode::NotPaired
    );
}

#[test]
fn validation_failures_are_typed_before_any_network_work() {
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    assert_eq!(
        controller
            .dispatch(AppAction::SaveDraft {
                session: AppSessionRef::new("host-1", "session-1"),
                text: "x".repeat(300 * 1024),
            })
            .unwrap_err()
            .app_error()
            .code,
        ErrorCode::InvalidInput
    );
}

#[test]
fn unpaired_diagnostics_snapshot_is_redacted_and_local() {
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    controller.dispatch(AppAction::LoadDiagnostics).unwrap();
    let report = diagnostics_of(&controller);
    let value: serde_json::Value = serde_json::from_str(&report.document_text).unwrap();
    assert!(!report.redacted_fields.is_empty());
    assert!(value.get("redactions").is_some());
    assert!(value.get("fields").is_some());
    assert!(report.last_failure_code.is_none());
    assert_eq!(report.document, report.document_text.as_bytes());
    assert!(!dir.path().join("diagnostics.json").exists());
}

#[test]
fn pairing_enables_hosts_drafts_and_redacted_diagnostics() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    access.host.lock().unwrap().host_id = "host-fixture-9f3".to_owned();
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());

    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    let prompt = prompt_of(&controller);
    assert_eq!(prompt.fingerprint, access.fingerprint());
    assert!(!prompt.fingerprint_display.is_empty());
    assert!(prompt.expires_at_unix_ms > 0);
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some(access.fingerprint()),
        })
        .unwrap();
    let outcome = outcome_of(&controller);
    assert!(outcome.code.is_none());
    assert_eq!(outcome.host_id.as_deref(), Some(prompt.host_id.as_str()));

    controller.dispatch(AppAction::RefreshShell).unwrap();
    let hosts = shell_of(&controller).hosts;
    assert_eq!(hosts.len(), 1);
    assert_eq!(hosts[0].host_id, prompt.host_id);

    let host_id = prompt.host_id.clone();
    let session_id = "session-1".to_owned();
    let session = AppSessionRef::new(host_id.clone(), session_id.clone());
    // An empty local cache is empty evidence, not an error.
    controller
        .dispatch(AppAction::LoadCachedMessageCount {
            session: session.clone(),
        })
        .unwrap();
    assert_eq!(
        shell_of(&controller)
            .cached_message
            .expect("cache evidence")
            .count,
        0
    );
    assert_eq!(
        controller
            .read_draft(host_id.clone(), session_id.clone())
            .unwrap(),
        None
    );
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "unsent draft text".into(),
        })
        .unwrap();
    assert_eq!(
        controller
            .read_draft(host_id.clone(), session_id.clone())
            .unwrap()
            .as_deref(),
        Some("unsent draft text")
    );
    // Empty text clears the draft, matching an emptied editor.
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: String::new(),
        })
        .unwrap();
    assert_eq!(
        controller
            .read_draft(host_id.clone(), session_id.clone())
            .unwrap(),
        None
    );
    // Explicit clear is idempotent.
    controller
        .dispatch(AppAction::ClearDraft { session })
        .unwrap();

    controller.dispatch(AppAction::RefreshDiagnostics).unwrap();
    let snapshot = diagnostics_of(&controller);
    assert_eq!(snapshot.hosts.len(), 1);
    assert_eq!(snapshot.hosts[0].label, "host-1");
    assert_eq!(snapshot.hosts[0].host_ref, host_id);
    assert!(!snapshot.document_text.contains(&host_id));
    assert!(!snapshot
        .summary
        .as_deref()
        .unwrap_or_default()
        .contains(&host_id));
    assert!(!String::from_utf8_lossy(&snapshot.document).contains(&host_id));

    assert!(!snapshot.document_text.contains("unsent draft"));
    assert!(!snapshot.document_text.contains(&host_id));
    assert!(snapshot
        .redacted_fields
        .iter()
        .any(|field| field == "message content"));
    assert!(snapshot
        .redacted_fields
        .iter()
        .any(|field| field == "pairing tokens"));
}

#[test]
fn pairing_cancel_reports_cancelled_and_allows_a_new_attempt() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());

    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    prompt_of(&controller);
    controller.dispatch(AppAction::PairingCancel).unwrap();
    let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some());
    assert!(pairing.prompt.is_none());
    assert_eq!(
        pairing.outcome.and_then(|outcome| outcome.code).as_deref(),
        Some("cancelled")
    );
    // A cancelled attempt leaves the profile unpaired.
    controller.dispatch(AppAction::RefreshShell).unwrap();
    assert!(shell_of(&controller).hosts.is_empty());

    // A cancelled attempt does not fence the next invitation.
    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    prompt_of(&controller);
    controller.dispatch(AppAction::PairingCancel).unwrap();
}

fn pair(controller: &std::sync::Arc<MobileAppController>, access: &FakeAccess) -> String {
    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    let prompt = prompt_of(controller);
    controller
        .dispatch(AppAction::PairingDecide {
            approved: true,
            expected_fingerprint: Some(access.fingerprint()),
        })
        .unwrap();
    let outcome = outcome_of(controller);
    assert!(outcome.code.is_none());
    assert_eq!(outcome.host_id.as_deref(), Some(prompt.host_id.as_str()));
    prompt.host_id
}

#[test]
fn memory_constructor_and_revision_accessors_work() {
    let dir = tempfile::tempdir().unwrap();
    let controller = MobileAppController::open(
        write_config(dir.path()),
        MemorySecretStore::new(),
        None,
        None,
    )
    .unwrap();
    controller.dispatch(AppAction::RefreshShell).unwrap();
    assert!(!whalerein_mobile::core_revision().is_empty());
}

#[test]
fn pairing_rejection_and_repeat_start_are_typed() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());

    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    prompt_of(&controller);
    // A second start while one is pending is a conflict.
    assert_eq!(
        controller
            .dispatch(AppAction::PairingStart {
                invitation: access.pairing_uri(),
            })
            .unwrap_err()
            .app_error()
            .code,
        ErrorCode::Conflict
    );
    controller
        .dispatch(AppAction::PairingDecide {
            approved: false,
            expected_fingerprint: None,
        })
        .unwrap();
    let outcome = outcome_of(&controller);
    assert_eq!(outcome.host_id, None);
    assert_eq!(outcome.code.as_deref(), Some("cancelled"));
    let _ = controller.dispatch(AppAction::RefreshShell);
    assert!(shell_of(&controller).hosts.is_empty());

    // After completion a fresh attempt is allowed.
    controller
        .dispatch(AppAction::PairingStart {
            invitation: access.pairing_uri(),
        })
        .unwrap();
    prompt_of(&controller);
    controller.dispatch(AppAction::PairingCancel).unwrap();
}

#[test]
fn forget_device_removes_pairing_and_revoke_is_terminal() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    let session = AppSessionRef::new(host_id.clone(), "session-1".to_owned());
    controller
        .dispatch(AppAction::SaveDraft {
            session: session.clone(),
            text: "draft".into(),
        })
        .unwrap();
    // Core requires explicit revocation before forgetting a paired identity.
    let error = controller.dispatch(AppAction::ForgetDevice).unwrap_err();
    assert_eq!(error.app_error().code, ErrorCode::Conflict);
    controller.dispatch(AppAction::RevokeDevice).unwrap();
    controller.dispatch(AppAction::ForgetDevice).unwrap();
    assert!(controller
        .read_draft(host_id.clone(), "session-1".to_owned())
        .is_err());
    let _ = controller.dispatch(AppAction::RefreshShell);
    assert!(shell_of(&controller).hosts.is_empty());

    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let _host_id = pair(&controller, &access);
    controller.dispatch(AppAction::RevokeDevice).unwrap();
    let _ = controller.dispatch(AppAction::RefreshShell);
    assert!(shell_of(&controller).hosts.is_empty());
}

// ---------------------------------------------------------------------------
// G10: queued events belong to the watch that produced them.
// ---------------------------------------------------------------------------

#[test]
fn host_monitor_reports_connection_transitions_without_a_watch() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    controller.dispatch(AppAction::RefreshShell).unwrap();

    controller
        .dispatch(AppAction::StartHostMonitor {
            host_ids: vec![host_id.clone()],
        })
        .unwrap();
    let deadline = Instant::now() + Duration::from_secs(10);
    let mut state = None;
    while Instant::now() < deadline {
        state = shell_of(&controller)
            .hosts
            .into_iter()
            .find(|host| host.host_id == host_id)
            .and_then(|host| host.connection_state);
        if state.as_deref() == Some("connected") {
            break;
        }
        std::thread::sleep(Duration::from_millis(50));
    }
    assert_eq!(state.as_deref(), Some("connected"));

    controller.dispatch(AppAction::StopHostMonitor).unwrap();
    controller.dispatch(AppAction::RefreshShell).unwrap();
    let state = shell_of(&controller)
        .hosts
        .into_iter()
        .find(|host| host.host_id == host_id)
        .and_then(|host| host.connection_state);
    assert_eq!(
        state.as_deref(),
        Some("disconnected"),
        "stopping the monitor closes the connection it opened"
    );
}

// ---------------------------------------------------------------------------
// Session observation: Core-owned question view, guard and answer flow.
// ---------------------------------------------------------------------------

// ---------------------------------------------------------------------------
// Queue, wait, exact approval and open-answer cancellation.
// ---------------------------------------------------------------------------

#[test]
fn retained_control_commands_are_listed_and_recovered_under_their_original_identity() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);

    controller
        .dispatch(AppAction::OpenConversation {
            session: AppSessionRef::new(host_id.clone(), "session-1"),
        })
        .unwrap();
    access.host.lock().unwrap().drop_command_receipts = true;
    assert!(controller.dispatch(AppAction::Interrupt).is_err());
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);

    controller
        .dispatch(AppAction::LoadRetainedOperations)
        .unwrap();
    let listed = shell_of(&controller).pending_operations;
    assert_eq!(listed.len(), 1);
    let pending = &listed[0];
    assert_eq!(pending.kind, "control");
    assert_eq!(pending.host_id.as_deref(), Some(host_id.as_str()));
    assert!(pending.session_id.is_none());
    assert_eq!(pending.status, "uncertain");
    assert!(pending.receipt.is_some());

    access.host.lock().unwrap().drop_command_receipts = false;
    controller
        .dispatch(AppAction::RecoverPendingCommand {
            operation_id: pending.operation_id.clone(),
        })
        .unwrap();
    let recovered = shell_of(&controller).pending_operations;
    assert_eq!(recovered.len(), 1);
    assert_eq!(recovered[0].operation_id, pending.operation_id);
    assert_eq!(recovered[0].kind, "control");
    assert_eq!(recovered[0].status, "confirmed");
    assert_eq!(
        recovered[0]
            .receipt
            .as_ref()
            .and_then(|receipt| receipt.request_id.as_deref()),
        Some(pending.operation_id.as_str())
    );
    controller
        .dispatch(AppAction::LoadRetainedOperations)
        .unwrap();
    assert!(shell_of(&controller).pending_operations.is_empty());
    // Recovery queried the original control command instead of issuing a new one.
    assert_eq!(access.host.lock().unwrap().commands_seen, 1);
    assert_eq!(
        controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: "missing-command".into(),
            })
            .unwrap_err()
            .app_error()
            .code,
        ErrorCode::NotFound
    );
}

// ---------------------------------------------------------------------------
// Committed history paging, exact reads and attachment transfers
// ---------------------------------------------------------------------------

fn transfer_of(controller: &MobileAppController, attachment_ref: &str) -> AttachmentTransfer {
    attachments_of(controller)
        .transfers
        .into_iter()
        .find(|transfer| transfer.attachment_ref == attachment_ref)
        .expect("known transfer")
}

fn is_terminal(transfer: &AttachmentTransfer) -> bool {
    matches!(
        transfer.state,
        TransferState::Completed | TransferState::Failed | TransferState::Cancelled
    )
}

fn wait_transfer(controller: &MobileAppController, attachment_ref: &str) -> AttachmentTransfer {
    let deadline = Instant::now() + Duration::from_secs(60);
    loop {
        controller
            .dispatch(AppAction::AttachmentTransfer {
                attachment_ref: attachment_ref.to_owned(),
                timeout_ms: 500,
            })
            .expect("known transfer");
        let transfer = transfer_of(controller, attachment_ref);
        if is_terminal(&transfer) {
            return transfer;
        }
        assert!(
            Instant::now() < deadline,
            "attachment transfer did not finish: {transfer:?}"
        );
    }
}

fn no_staging_files(directory: &std::path::Path) -> bool {
    std::fs::read_dir(directory).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".whalerein-download-")
    })
}

#[allow(clippy::too_many_arguments)]
fn begin_download(
    controller: &MobileAppController,
    host_id: &str,
    session_id: &str,
    reference: &str,
    destination: &std::path::Path,
    name: Option<&str>,
    overwrite: bool,
) {
    controller
        .dispatch(AppAction::BeginAttachmentDownload {
            session: AppSessionRef::new(host_id, session_id),
            attachment_ref: reference.into(),
            destination: destination.to_string_lossy().into_owned(),
            file_name: name.map(str::to_owned),
            overwrite,
            media_type: "application/octet-stream".into(),
            name: name.unwrap_or(reference).to_owned(),
        })
        .expect("begin download");
}

#[test]
fn verified_attachment_download_reports_progress_and_commits_the_file() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    let bytes = (0..200 * 1024)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    let mut object =
        FakeAttachmentObject::new("session-1", "attachment-1", "report.bin", bytes.clone());
    object.policy.max_chunk_bytes = 32 * 1024;
    access.host.lock().unwrap().put_attachment(object);
    let destination = dir.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();

    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    let terminal = wait_transfer(&controller, "attachment-1");
    assert_eq!(terminal.state, TransferState::Completed, "{terminal:?}");
    let download = terminal.result.expect("verified download");
    assert!(download.verified);
    assert_eq!(download.bytes, bytes.len() as u64);
    assert_eq!(download.name, "report.bin");
    assert_eq!(download.media_type, "application/octet-stream");
    assert_eq!(
        download.path,
        destination.join("report.bin").to_string_lossy()
    );
    assert_eq!(std::fs::read(&download.path).unwrap(), bytes);
    assert!(no_staging_files(&destination));
    // Progress never exceeds the declared total.
    assert_eq!(terminal.total, bytes.len() as u64);
    assert!(terminal.received <= terminal.total);
    // The terminal projection stays available for late readers.
    assert_eq!(
        transfer_of(&controller, "attachment-1").state,
        TransferState::Completed
    );
}

#[test]
fn attachment_metadata_is_readable_without_a_download() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    access
        .host
        .lock()
        .unwrap()
        .put_attachment(FakeAttachmentObject::new(
            "session-1",
            "attachment-1",
            "outside-window.txt",
            b"older message".to_vec(),
        ));

    controller
        .dispatch(AppAction::DescribeAttachment {
            session: AppSessionRef::new(host_id.clone(), "session-1"),
            attachment_ref: "attachment-1".into(),
        })
        .unwrap();
    let attachments = attachments_of(&controller);
    let descriptor = attachments
        .descriptors
        .into_iter()
        .find(|descriptor| descriptor.attachment_ref == "attachment-1")
        .expect("descriptor");
    assert_eq!(descriptor.name, "outside-window.txt");
    assert_eq!(descriptor.media_type, "application/octet-stream");
    assert_eq!(descriptor.size, 13);
    assert!(descriptor.available);

    let error = controller
        .dispatch(AppAction::DescribeAttachment {
            session: AppSessionRef::new("host-missing", "session-1"),
            attachment_ref: "attachment-1".into(),
        })
        .unwrap_err();
    assert_eq!(error.app_error().code, ErrorCode::NotFound);
}

#[test]
fn missing_name_uses_a_media_derived_name_and_collisions_preserve_existing_files() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    let mut object =
        FakeAttachmentObject::new("session-1", "attachment-1", "", b"png bytes".to_vec());
    object.media_type = "image/png".into();
    access.host.lock().unwrap().put_attachment(object);
    let destination = dir.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();

    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    let first = wait_transfer(&controller, "attachment-1");
    assert_eq!(first.state, TransferState::Completed);
    assert_eq!(first.result.unwrap().name, "attachment.png");

    // The second transfer collides with the committed final file.
    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    let collision = wait_transfer(&controller, "attachment-1");
    assert_eq!(collision.state, TransferState::Failed);
    assert_eq!(
        collision.error.as_ref().map(|error| error.code.as_str()),
        Some("conflict")
    );
    assert_eq!(
        std::fs::read(destination.join("attachment.png")).unwrap(),
        b"png bytes"
    );
    assert!(no_staging_files(&destination));
}

#[test]
fn integrity_failure_unavailable_and_cancellation_leave_no_partial_file() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    let destination = dir.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();

    // Integrity failure: the Host serves a digest that does not match.
    let mut object = FakeAttachmentObject::new(
        "session-1",
        "attachment-1",
        "corrupt.bin",
        vec![7u8; 64 * 1024],
    );
    object.policy.max_chunk_bytes = 16 * 1024;
    {
        let mut host = access.host.lock().unwrap();
        host.put_attachment(object);
        host.attachment_plaintext_sha256 = Some(vec![0u8; 32]);
    }
    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    let failed = wait_transfer(&controller, "attachment-1");
    assert_eq!(failed.state, TransferState::Failed);
    assert_eq!(
        failed.error.as_ref().map(|error| error.code.as_str()),
        Some("payload_digest_mismatch")
    );
    assert!(!destination.join("corrupt.bin").exists());
    assert!(no_staging_files(&destination));

    // Unavailable occurrence.
    access.host.lock().unwrap().attachment_plaintext_sha256 = None;
    access.host.lock().unwrap().attachment_open_error = Some(whalerein_proto::ErrorCode::NotFound);
    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    let unavailable = wait_transfer(&controller, "attachment-1");
    assert_eq!(unavailable.state, TransferState::Failed);
    assert_eq!(
        unavailable.error.as_ref().map(|error| error.code.as_str()),
        Some("not_found")
    );

    // Cancellation stops an in-flight transfer and cleans staging.
    access.host.lock().unwrap().attachment_open_error = None;
    access.host.lock().unwrap().attachment_open_delay_ms = 120;
    let mut object = FakeAttachmentObject::new(
        "session-1",
        "attachment-1",
        "cancel.bin",
        vec![5u8; 64 * 1024],
    );
    object.policy.max_chunk_bytes = 16 * 1024;
    access.host.lock().unwrap().put_attachment(object);
    begin_download(
        &controller,
        &host_id,
        "session-1",
        "attachment-1",
        &destination,
        None,
        false,
    );
    std::thread::sleep(Duration::from_millis(50));
    controller
        .dispatch(AppAction::CancelAttachment {
            attachment_ref: "attachment-1".into(),
        })
        .unwrap();
    let cancelled = wait_transfer(&controller, "attachment-1");
    assert_eq!(cancelled.state, TransferState::Cancelled);
    assert_eq!(
        cancelled.error.as_ref().map(|error| error.code.as_str()),
        Some("cancelled")
    );
    assert!(!destination.join("cancel.bin").exists());
    assert!(no_staging_files(&destination));
}

// Account and device Settings: default Host scope, typed status, diagnostics.
// ---------------------------------------------------------------------------

#[test]
fn default_host_persists_with_its_instance_and_reports_through_the_shell() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    controller.dispatch(AppAction::RefreshShell).unwrap();

    // Pairing records the first authorized Host as the default.
    assert_eq!(
        shell_of(&controller).default_host.as_deref(),
        Some(host_id.as_str())
    );
    // Selecting the same authorized Host is idempotent and persists.
    controller
        .dispatch(AppAction::SelectDefaultHost {
            host_id: host_id.clone(),
        })
        .unwrap();
    let shell = shell_of(&controller);
    assert_eq!(shell.default_host.as_deref(), Some(host_id.as_str()));
    assert_eq!(shell.service, "standalone");
    assert_eq!(shell.account_state, "not_applicable");
    assert_eq!(shell.device_access, "ready");

    // A second data directory is a separate instance and sees no default.
    let other_dir = tempfile::tempdir().unwrap();
    let other_controller = new_controller(other_dir.path());
    other_controller.dispatch(AppAction::RefreshShell).unwrap();
    assert!(shell_of(&other_controller).default_host.is_none());

    // Reopening the same instance still has the default after a restart.
    let reopened_controller = new_controller(dir.path());
    reopened_controller
        .dispatch(AppAction::RefreshShell)
        .unwrap();
    assert_eq!(
        shell_of(&reopened_controller).default_host.as_deref(),
        Some(host_id.as_str())
    );
}

#[test]
fn selecting_an_unauthorized_default_host_is_typed_and_keeps_the_old_value() {
    let runtime = tokio::runtime::Runtime::new().unwrap();
    let access = runtime.block_on(FakeAccess::start());
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let host_id = pair(&controller, &access);
    controller
        .dispatch(AppAction::SelectDefaultHost {
            host_id: host_id.clone(),
        })
        .unwrap();

    let error = controller
        .dispatch(AppAction::SelectDefaultHost {
            host_id: "not-an-authorized-host".to_owned(),
        })
        .unwrap_err();
    assert!(matches!(
        error.app_error().code,
        ErrorCode::NotPaired | ErrorCode::NotFound | ErrorCode::Unavailable | ErrorCode::Conflict
    ));
    controller.dispatch(AppAction::RefreshShell).unwrap();
    assert_eq!(
        shell_of(&controller).default_host.as_deref(),
        Some(host_id.as_str())
    );
}

#[test]
fn unpaired_status_is_typed_without_cloud_state() {
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    controller.dispatch(AppAction::RefreshShell).unwrap();
    let shell = shell_of(&controller);
    assert_eq!(shell.service, "standalone");
    assert_eq!(shell.account_state, "not_applicable");
    assert_eq!(shell.device_access, "unpaired");
    assert!(shell.default_host.is_none());
    assert!(!shell.remote_signout_pending);
    assert!(shell.testing_environment.is_none());
    assert!(shell.cloud.current_session_id.is_none());
}

#[test]
fn diagnostic_snapshot_is_one_capture_and_refreshes_explicitly() {
    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());

    controller.dispatch(AppAction::LoadDiagnostics).unwrap();
    let snapshot = diagnostics_of(&controller);
    assert_eq!(snapshot.document, snapshot.document_text.as_bytes());
    assert!(!snapshot
        .capture_id
        .as_deref()
        .unwrap_or_default()
        .is_empty());
    assert!(snapshot.captured_at_unix_ms.unwrap_or_default() > 0);
    assert!(!snapshot.summary.as_deref().unwrap_or_default().is_empty());
    assert!(snapshot
        .summary
        .as_deref()
        .unwrap_or_default()
        .contains(snapshot.capture_id.as_deref().unwrap_or_default()));

    assert!(!dir.path().join("snapshot.json").exists());

    // Repeated loads do not replace the retained capture.
    controller.dispatch(AppAction::LoadDiagnostics).unwrap();
    let again = diagnostics_of(&controller);
    assert_eq!(again.capture_id, snapshot.capture_id);
    assert_eq!(again.document, snapshot.document);

    // Only an explicit refresh creates a new capture.
    controller.dispatch(AppAction::RefreshDiagnostics).unwrap();
    let refreshed = diagnostics_of(&controller);
    assert_ne!(refreshed.capture_id, snapshot.capture_id);
    controller.dispatch(AppAction::LoadDiagnostics).unwrap();
    assert_eq!(diagnostics_of(&controller).document, refreshed.document);

    // Clearing drops the retained document and keeps the projection usable.
    controller.dispatch(AppAction::ClearDiagnostics).unwrap();
    let cleared = diagnostics_of(&controller);
    assert!(cleared.capture_id.is_none());
    assert!(cleared.document.is_empty());
}

/// HOST-5: an attempt that never reaches a prompt must report `timeout` and
/// fence itself, so an immediate retry is not refused as a conflict.
#[test]
fn pairing_start_timeout_allows_a_retry() {
    use std::sync::atomic::{AtomicBool, Ordering};
    use std::sync::Arc;

    // A TCP listener that completes the HTTP connection but never answers keeps
    // the Core pairing HELLO pending past the binding's 20 s prompt window.
    let listener = std::net::TcpListener::bind("127.0.0.1:0").unwrap();
    listener.set_nonblocking(true).unwrap();
    let port = listener.local_addr().unwrap().port();
    let stop = Arc::new(AtomicBool::new(false));
    let thread_stop = stop.clone();
    let server = std::thread::spawn(move || {
        let mut held = Vec::new();
        while !thread_stop.load(Ordering::SeqCst) {
            match listener.accept() {
                Ok((stream, _)) => held.push(stream),
                Err(error) if error.kind() == std::io::ErrorKind::WouldBlock => {
                    std::thread::sleep(Duration::from_millis(10));
                }
                Err(_) => break,
            }
        }
        drop(held);
    });

    let dir = tempfile::tempdir().unwrap();
    let controller = new_controller(dir.path());
    let invitation =
        format!("whalerein://pair?v=1&access=http%3A%2F%2F127.0.0.1%3A{port}&host=host-1&token=t");

    let started = Instant::now();
    controller
        .dispatch(AppAction::PairingStart {
            invitation: invitation.clone(),
        })
        .expect("start");
    let outcome = outcome_of(&controller);
    assert_eq!(
        outcome.code.as_deref(),
        Some("timeout"),
        "the HELLO is never answered: {outcome:?}"
    );
    assert!(
        started.elapsed() >= Duration::from_secs(19),
        "the prompt wait is the documented 20 s window: {:?}",
        started.elapsed()
    );

    controller
        .dispatch(AppAction::PairingStart {
            invitation: invitation.clone(),
        })
        .expect("a timed-out attempt gave the caller no prompt, so the retry must not be refused");

    controller.dispatch(AppAction::PairingCancel).unwrap();
    stop.store(true, Ordering::SeqCst);
    server.join().unwrap();
}
