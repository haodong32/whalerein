use super::*;
use crate::api::test_support::{FakeAccess, FakeAttachmentObject, FakeSealedAttachment};
use crate::api::{ClientConfig, ClientService, Core, MemorySecretStore, PairingDecision};
use crate::diagnostics::journal::CapturingSink;
use std::sync::Arc;

fn attachment(session: &str, reference: &str, name: &str, bytes: Vec<u8>) -> FakeAttachmentObject {
    FakeAttachmentObject::new(session, reference, name, bytes)
}

fn legacy_v2_golden() -> (String, Vec<u8>, FakeSealedAttachment) {
    let raw = include_str!("../../../../proto/v1/testdata/attachment_stream_v4.json");
    let document: serde_json::Value = serde_json::from_str(raw).unwrap();
    let legacy = &document["legacy_v2"];
    let reference = legacy["attachment_ref"].as_str().unwrap().to_owned();
    let plaintext = hex::decode(legacy["plaintext_hex"].as_str().unwrap()).unwrap();
    let sealed = FakeSealedAttachment {
        key: hex::decode(legacy["key_hex"].as_str().unwrap()).unwrap(),
        nonce: hex::decode(legacy["nonce_hex"].as_str().unwrap()).unwrap(),
        ciphertext: hex::decode(legacy["ciphertext_hex"].as_str().unwrap()).unwrap(),
        plaintext_sha256: hex::decode(legacy["plaintext_sha256_hex"].as_str().unwrap()).unwrap(),
        plaintext_bytes: legacy["plaintext_bytes"].as_u64().unwrap(),
    };
    assert_eq!(sealed.nonce.len(), 12);
    (reference, plaintext, sealed)
}

async fn paired() -> (tempfile::TempDir, Core, FakeAccess) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("client.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let secrets = Arc::new(MemorySecretStore::new());
    let core = Core::open(&path, secrets).unwrap();
    let access = FakeAccess::start().await;
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    (directory, core, access)
}

async fn paired_with_sink() -> (tempfile::TempDir, Core, FakeAccess, Arc<CapturingSink>) {
    let directory = tempfile::tempdir().unwrap();
    let path = directory.path().join("client.toml");
    Core::write_config(
        &path,
        &ClientConfig::new(ClientService::Standalone, "instance"),
    )
    .unwrap();
    let sink = Arc::new(CapturingSink::default());
    let secrets = Arc::new(MemorySecretStore::new());
    let core = Core::open_with_diagnostic_sink(&path, secrets, sink.clone()).unwrap();
    let access = FakeAccess::start().await;
    core.pair(&access.pairing_uri(), |_| PairingDecision::approve())
        .await
        .unwrap();
    sink.0.lock().unwrap().clear();
    (directory, core, access, sink)
}

fn reference() -> AttachmentReference {
    AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        "attachment-1",
    )
}

fn request(destination: &Path) -> DownloadRequest {
    DownloadRequest::new(reference(), destination)
}

fn files(directory: &Path) -> Vec<String> {
    let mut names = std::fs::read_dir(directory)
        .unwrap()
        .map(|entry| entry.unwrap().file_name().to_string_lossy().into_owned())
        .collect::<Vec<_>>();
    names.sort();
    names
}

fn no_staging(directory: &Path) {
    assert!(
        files(directory)
            .iter()
            .all(|name| !name.starts_with(".whalerein-download-")),
        "staging data must be removed: {:?}",
        files(directory)
    );
}

#[tokio::test]
async fn empty_file_completes_with_an_empty_verified_result() {
    let (directory, core, access) = paired().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "empty.txt",
        Vec::new(),
    ));
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();
    assert_eq!(outcome.bytes, 0);
    assert_eq!(outcome.sha256, crate::util::sha256_hex(&[]));
    assert_eq!(std::fs::read(outcome.path).unwrap(), Vec::<u8>::new());
}

#[tokio::test]
async fn foreign_scope_and_missing_occurrences_fail_before_reading_bytes() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();

    let foreign_host = AttachmentReference::new(
        SessionKey::new("host-2", "session-1").unwrap(),
        "attachment-1",
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(foreign_host, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "not_found");
    assert_eq!(access.host.lock().unwrap().attachment_open_calls, 0);

    access.host.lock().unwrap().put_attachment(attachment(
        "session-2",
        "attachment-1",
        "private.bin",
        b"foreign".to_vec(),
    ));
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "forbidden");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);

    let missing = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        "attachment-missing",
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(missing, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "not_found");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn unsafe_names_and_oversize_or_unsupported_reads_fail_before_bytes() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "../escape.bin",
        b"data".to_vec(),
    ));

    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_argument");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);

    let error = core
        .download_attachment(
            request(&destination).file_name("../escape.bin"),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_argument");

    // An object above the Host total policy is rejected by the Host.
    let mut object = attachment("session-1", "attachment-1", "huge.bin", vec![7; 16]);
    object.policy.max_total_bytes = 8;
    object.policy.max_chunk_bytes = 8;
    access.host.lock().unwrap().put_attachment(object);
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_too_large");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);

    // A local total policy rejects the declared size before any object read.
    let mut object = attachment("session-1", "attachment-1", "local.bin", vec![7; 16]);
    object.policy.max_total_bytes = 1024;
    object.policy.max_chunk_bytes = 1024;
    access.host.lock().unwrap().put_attachment(object);
    let limits = AttachmentLimits {
        max_total_bytes: 8,
        ..AttachmentLimits::default()
    };
    let error = core
        .download_attachment_with_limits(
            request(&destination),
            limits,
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_too_large");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);

    // Unsupported storage is an explicit capability result.
    access.host.lock().unwrap().attachment_unsupported = true;
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "unsupported_capability");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn local_concurrency_and_byte_reservations_are_bounded_and_released() {
    let manager = Arc::new(Downloads::new());
    let cancellation = Cancellation::new();
    let first = manager.acquire(1, &cancellation).await.unwrap();
    let waiting = {
        let manager = manager.clone();
        let cancellation = cancellation.clone();
        tokio::spawn(async move { manager.acquire(1, &cancellation).await })
    };
    tokio::time::sleep(Duration::from_millis(20)).await;
    assert!(!waiting.is_finished());
    drop(first);
    let second = waiting.await.unwrap().unwrap();
    assert_eq!(manager.active(), 1);
    drop(second);
    assert_eq!(manager.active(), 0);

    let mut slot = manager.acquire(1, &cancellation).await.unwrap();
    slot.reserve(10, 10).unwrap();
    assert!(slot.reserve(1, 10).is_err());
    drop(slot);
    let mut slot = manager.acquire(1, &cancellation).await.unwrap();
    slot.reserve(10, 10).unwrap();
}

#[tokio::test]
async fn collision_preserves_existing_bytes_and_explicit_replacement_commits() {
    let (directory, core, access) = paired().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "report.bin",
        b"new bytes".to_vec(),
    ));
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let target = destination.join("report.bin");
    std::fs::write(&target, b"existing").unwrap();

    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "conflict");
    assert_eq!(std::fs::read(&target).unwrap(), b"existing");
    no_staging(&destination);

    let outcome = core
        .download_attachment(
            request(&destination).overwrite(true),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(outcome.path, target);
    assert_eq!(std::fs::read(&target).unwrap(), b"new bytes");
    no_staging(&destination);
}

#[cfg(unix)]
#[tokio::test]
async fn denied_destination_and_failed_finalization_preserve_existing_data() {
    if unsafe { libc::geteuid() } == 0 {
        // Root bypasses directory permissions; the platform job without
        // root executes this case.
        return;
    }
    let (directory, core, access) = paired().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "report.bin",
        b"bytes".to_vec(),
    ));
    let denied = directory.path().join("denied");
    std::fs::create_dir(&denied).unwrap();
    use std::os::unix::fs::PermissionsExt;
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o500)).unwrap();
    let error = core
        .download_attachment(request(&denied), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "internal");
    std::fs::set_permissions(&denied, std::fs::Permissions::from_mode(0o700)).unwrap();
    assert!(files(&denied).is_empty());

    // A directory at the final name is never replaced, even with overwrite.
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let target = destination.join("report.bin");
    std::fs::create_dir(&target).unwrap();
    let error = core
        .download_attachment(
            request(&destination).overwrite(true),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "internal");
    assert!(target.is_dir());
    no_staging(&destination);
}

#[tokio::test]
async fn diagnostics_report_counts_and_limits_without_names_paths_or_occurrences() {
    let (directory, core, access, sink) = paired_with_sink().await;
    let bytes = vec![4u8; 40 * 1024];
    let mut object = attachment(
        "session-1",
        "attachment-1",
        "secret-name.bin",
        bytes.clone(),
    );
    object.policy.max_chunk_bytes = 16 * 1024;
    object.policy.max_total_bytes = 1024 * 1024;
    access.host.lock().unwrap().put_attachment(object);
    let destination = directory.path().join("private-download-directory");
    std::fs::create_dir(&destination).unwrap();
    core.download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();

    let events = sink.0.lock().unwrap().clone();
    let text = serde_json::to_string(&events).unwrap();
    assert!(text.contains("\"event\":\"attachment_transfer\""));
    assert!(text.contains("\"stage\":\"download_admission\""));
    assert!(text.contains("\"stage\":\"download_verify\""));
    assert!(text.contains("\"stage\":\"download_commit\""));
    assert!(text.contains("\"bytes\":40960"));
    assert!(!text.contains("secret-name.bin"));
    assert!(!text.contains("private-download-directory"));
    assert!(!text.contains("attachment-1"));
    assert!(!text.contains("session-1"));
    assert!(!text.contains(&crate::util::sha256_hex(&bytes)));
    assert!(!text.contains("report"));
    let stages = events
        .iter()
        .filter(|event| event["event"] == "operation_diagnostic")
        .map(|event| event["stage"].as_str().unwrap().to_owned())
        .collect::<Vec<_>>();
    assert!(stages.iter().any(|stage| stage == "download_open"));
    assert!(stages.iter().any(|stage| stage == "download_verify"));
}

#[tokio::test]
async fn local_save_failure_diagnostics_carry_only_a_stable_code() {
    let (directory, core, access, sink) = paired_with_sink().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "../escape.bin",
        b"data".to_vec(),
    ));
    let destination = directory.path().join("private-download-directory");
    std::fs::create_dir(&destination).unwrap();
    let _ = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    let events = sink.0.lock().unwrap().clone();
    let text = serde_json::to_string(&events).unwrap();
    assert!(text.contains("invalid_name"));
    assert!(!text.contains("escape.bin"));
    assert!(!text.contains("private-download-directory"));
    assert!(!text.contains("attachment-1"));
    assert!(files(&destination).is_empty());
}

#[tokio::test]
async fn an_unnamed_image_uses_a_media_derived_default_file_name() {
    let (directory, core, access) = paired().await;
    let bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
    let mut object = attachment("session-1", "attachment-1", "", bytes.clone());
    object.media_type = "image/png".into();
    access.host.lock().unwrap().put_attachment(object);
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();
    assert_eq!(outcome.name, "attachment.png");
    assert_eq!(outcome.path, destination.join("attachment.png"));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
}

#[tokio::test]
async fn metadata_and_download_treat_a_whitespace_only_suggestion_as_absent() {
    let (directory, core, access) = paired().await;
    let bytes = vec![0x89, b'P', b'N', b'G', 1, 2, 3];
    let mut object = attachment("session-1", "attachment-1", "   ", bytes.clone());
    object.media_type = "image/png".into();
    access.host.lock().unwrap().put_attachment(object);
    let descriptor = core.attachment_metadata(&reference()).await.unwrap();
    assert_eq!(descriptor.name, "attachment.png");
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();
    assert_eq!(outcome.name, "attachment.png");
    assert_eq!(outcome.path, destination.join("attachment.png"));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
}

#[tokio::test]
async fn streams_a_multi_frame_object_into_the_verified_final_file() {
    let (directory, core, access) = paired().await;
    let bytes = (0..(2 * 1024 * 1024 + 31))
        .map(|index| (index % 253) as u8)
        .collect::<Vec<_>>();
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "stream.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let mut progress_events = Vec::new();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |progress| {
            progress_events.push(progress.received);
        })
        .await
        .unwrap();
    assert_eq!(outcome.bytes, bytes.len() as u64);
    assert_eq!(outcome.sha256, crate::util::sha256_hex(&bytes));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
    assert!(progress_events.windows(2).all(|pair| pair[0] <= pair[1]));
    assert!(progress_events
        .iter()
        .any(|received| *received > 0 && *received < outcome.bytes));
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn streamed_download_matrix_handles_exact_frame_boundaries() {
    use whalerein_crypto::attachment_stream::FRAME_BYTES;

    let (directory, core, access) = paired().await;
    for (index, len) in [
        0usize,
        1,
        FRAME_BYTES - 1,
        FRAME_BYTES,
        FRAME_BYTES + 1,
        FRAME_BYTES * 2,
    ]
    .into_iter()
    .enumerate()
    {
        let bytes = (0..len)
            .map(|offset| (offset % 251) as u8)
            .collect::<Vec<_>>();
        {
            let mut host = access.host.lock().unwrap();
            host.attachment_streaming = true;
            host.put_attachment(attachment(
                "session-1",
                "attachment-1",
                &format!("frame-{index}.bin"),
                bytes.clone(),
            ));
        }
        let destination = directory.path().join(format!("frames-{index}"));
        std::fs::create_dir(&destination).unwrap();
        let mut progress = Vec::new();
        let outcome = core
            .download_attachment(request(&destination), &Cancellation::new(), |update| {
                progress.push(update.received);
            })
            .await
            .unwrap_or_else(|error| panic!("frame boundary size {len}: {error}"));
        assert_eq!(outcome.bytes, len as u64, "size {len}");
        assert_eq!(
            outcome.sha256,
            crate::util::sha256_hex(&bytes),
            "size {len}"
        );
        assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes, "size {len}");
        assert!(
            progress.windows(2).all(|pair| pair[0] <= pair[1]),
            "progress must not regress at size {len}: {progress:?}"
        );
        assert_eq!(
            progress.last().copied(),
            Some(len as u64),
            "final progress at size {len}"
        );
        no_staging(&destination);
    }
}

#[tokio::test]
async fn a_retry_after_a_failed_stream_starts_over_and_commits_the_full_object() {
    let (directory, core, access) = paired().await;
    let bytes = (0..(2 * 1024 * 1024 + 17))
        .map(|offset| (offset % 251) as u8)
        .collect::<Vec<_>>();
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.relay_tamper = true;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "retry.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "security_error");
    assert!(files(&destination).is_empty());
    no_staging(&destination);

    access.host.lock().unwrap().relay_tamper = false;
    let mut progress = Vec::new();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |update| {
            progress.push(update.received);
        })
        .await
        .expect("a new transfer after a failed stream");
    assert_eq!(outcome.bytes, bytes.len() as u64);
    assert_eq!(outcome.sha256, crate::util::sha256_hex(&bytes));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
    assert_eq!(
        progress.first().copied(),
        Some(0),
        "the retry is a fresh transfer, not a resume from the failed staging data"
    );
    assert!(progress.windows(2).all(|pair| pair[0] <= pair[1]));
    no_staging(&destination);
    assert!(
        access.host.lock().unwrap().relay_object_reads >= 2,
        "the object was read again from the start"
    );
}

#[tokio::test]
async fn a_wrong_plaintext_digest_aborts_the_object_stream_and_cleans_up() {
    let (directory, core, access) = paired().await;
    let bytes = vec![3u8; 1024 * 1024 + 7];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.attachment_plaintext_sha256 = Some(vec![0u8; 32]);
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "wrong-digest.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn a_frame_stream_truncated_after_its_reference_is_rejected_and_cleans_up() {
    let (directory, core, access) = paired().await;
    let bytes = vec![8u8; 4096];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        // The reference matches the short body, but the frame stream ends
        // inside its first frame.
        host.attachment_truncate_ciphertext = Some(10);
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "truncated.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[test]
fn golden_stream_vector_decodes_with_the_independent_implementation() {
    // Generated by an independent Python `cryptography` implementation of
    // the STREAM BE32 nonce layout, never by this crate.
    let raw = include_str!("../../../../proto/v1/testdata/attachment_stream_v4.json");
    let document: serde_json::Value = serde_json::from_str(raw).unwrap();
    assert_eq!(document["profile"], "whalerein/attachment/v4");
    assert_eq!(document["frame_plaintext_bytes"], 1024 * 1024);
    assert_eq!(document["tag_bytes"], 16);
    let vectors = document["vectors"].as_array().unwrap();
    assert!(!vectors.is_empty());
    for vector in vectors {
        let key = hex::decode(vector["key_hex"].as_str().unwrap()).unwrap();
        let nonce = hex::decode(vector["nonce_hex"].as_str().unwrap()).unwrap();
        let plaintext_bytes = vector["plaintext_bytes"].as_u64().unwrap();
        let aad = vector["aad_utf8"].as_str().unwrap().as_bytes().to_vec();
        assert_eq!(
            attachment_stream_aad(&nonce, plaintext_bytes),
            aad,
            "AAD construction must match the documented format"
        );
        let frames = vector["frames"].as_array().unwrap();
        let mut ciphertext = Vec::new();
        for (index, frame) in frames.iter().enumerate() {
            let sealed = hex::decode(frame["ciphertext_hex"].as_str().unwrap()).unwrap();
            let plaintext_frame = frame["plaintext_bytes"].as_u64().unwrap();
            assert_eq!(
                frame["ciphertext_bytes"].as_u64().unwrap(),
                sealed.len() as u64
            );
            if index + 1 == frames.len() {
                assert!(plaintext_frame <= STREAM_FRAME_PLAINTEXT_BYTES as u64);
            } else {
                assert_eq!(
                    plaintext_frame, STREAM_FRAME_PLAINTEXT_BYTES as u64,
                    "non-final frames are exactly one MiB of plaintext"
                );
            }
            ciphertext.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
            ciphertext.extend_from_slice(&sealed);
        }
        assert_eq!(
            vector["ciphertext_bytes"].as_u64().unwrap(),
            ciphertext.len() as u64
        );
        assert_eq!(
            crate::util::sha256_hex(&ciphertext),
            vector["ciphertext_sha256_hex"].as_str().unwrap()
        );
        let mut reader =
            FrameReader::new(&key, &nonce, aad, ciphertext.len() as u64, plaintext_bytes).unwrap();
        let mut emitted = Vec::new();
        reader
            .feed(&ciphertext, &mut |frame| {
                emitted.extend_from_slice(frame);
                Ok(())
            })
            .unwrap();
        let summary = reader.finish().unwrap();
        let expected_plaintext = hex::decode(vector["plaintext_hex"].as_str().unwrap()).unwrap();
        assert_eq!(emitted, expected_plaintext);
        assert_eq!(summary.plaintext_bytes, plaintext_bytes);
        assert_eq!(summary.frames as usize, frames.len());
        assert_eq!(
            hex::encode(summary.plaintext_sha256),
            vector["plaintext_sha256_hex"].as_str().unwrap()
        );
    }
}

#[tokio::test]
async fn legacy_v2_whole_object_downloads_when_access_does_not_stream() {
    let (directory, core, access) = paired().await;
    let bytes = (0..4096)
        .map(|index| (index % 251) as u8)
        .collect::<Vec<_>>();
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = false;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "legacy-v2.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();
    assert_eq!(outcome.bytes, bytes.len() as u64);
    assert_eq!(outcome.sha256, crate::util::sha256_hex(&bytes));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn legacy_v2_golden_vector_downloads_end_to_end() {
    let (attachment_ref, plaintext, sealed) = legacy_v2_golden();
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = false;
        host.put_attachment(
            FakeAttachmentObject::new(
                "session-1",
                attachment_ref.as_str(),
                "legacy.txt",
                plaintext.clone(),
            )
            .with_sealed(sealed),
        );
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let reference = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        attachment_ref.as_str(),
    );
    let outcome = core
        .download_attachment(
            DownloadRequest::new(reference, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap();
    assert_eq!(outcome.name, "legacy.txt");
    assert_eq!(outcome.bytes, 37);
    assert_eq!(
        outcome.sha256,
        "a916d60fd81b5253471772765465cff54e9f32b1e3b64fbaccc3350e13e83648"
    );
    assert_eq!(std::fs::read(&outcome.path).unwrap(), plaintext);
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn tampered_legacy_v2_record_fails_authentication_and_cleans_up() {
    let (attachment_ref, plaintext, mut sealed) = legacy_v2_golden();
    let last = sealed.ciphertext.last_mut().unwrap();
    *last ^= 1;
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = false;
        host.put_attachment(
            FakeAttachmentObject::new(
                "session-1",
                attachment_ref.as_str(),
                "legacy-tampered.txt",
                plaintext,
            )
            .with_sealed(sealed),
        );
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let reference = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        attachment_ref.as_str(),
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(reference, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert!(
        matches!(&error, CoreError::Security(message) if message.contains("authentication failed")),
        "tampered legacy record must fail authentication: {error:?}"
    );
    assert_eq!(error.code(), "security_error");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn legacy_v2_record_with_mismatched_declared_length_is_rejected_before_reading() {
    let (attachment_ref, plaintext, mut sealed) = legacy_v2_golden();
    // The whole-object profile has one 16-byte tag; the 37-byte declared
    // plaintext implies 53 ciphertext bytes, but the object has only 52.
    sealed.ciphertext.pop();
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = false;
        host.put_attachment(
            FakeAttachmentObject::new(
                "session-1",
                attachment_ref.as_str(),
                "legacy-short.txt",
                plaintext,
            )
            .with_sealed(sealed),
        );
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let reference = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        attachment_ref.as_str(),
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(reference, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert_eq!(
        access.host.lock().unwrap().relay_object_reads,
        0,
        "legacy length mismatch must fail before reading ciphertext"
    );
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn legacy_v2_record_with_wrong_plaintext_digest_is_rejected() {
    let (attachment_ref, plaintext, mut sealed) = legacy_v2_golden();
    sealed.plaintext_sha256 = vec![0u8; 32];
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = false;
        host.put_attachment(
            FakeAttachmentObject::new(
                "session-1",
                attachment_ref.as_str(),
                "legacy-wrong-digest.txt",
                plaintext,
            )
            .with_sealed(sealed),
        );
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let reference = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        attachment_ref.as_str(),
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(reference, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
    assert!(access.host.lock().unwrap().relay_object_reads > 0);
}

#[tokio::test]
async fn an_oversized_attachment_reference_is_rejected_before_any_host_call() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let oversized = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        "a".repeat(2049),
    );
    let error = core
        .download_attachment(
            DownloadRequest::new(oversized, &destination),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "invalid_argument");
    assert_eq!(access.host.lock().unwrap().attachment_open_calls, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn transfer_only_metadata_is_rejected_before_any_object_read() {
    let (directory, core, access) = paired().await;
    let mut object = attachment("session-1", "attachment-1", "legacy.bin", b"bytes".to_vec());
    object.transfer_only = true;
    access.host.lock().unwrap().put_attachment(object);
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "security_error");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn a_zero_declared_size_uses_the_object_plaintext_length() {
    let (directory, core, access) = paired().await;
    let bytes = vec![5u8; 4096];
    let mut object = attachment(
        "session-1",
        "attachment-1",
        "unknown-size.bin",
        bytes.clone(),
    );
    object.metadata_size = Some(0);
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.put_attachment(object);
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let mut totals = Vec::new();
    let outcome = core
        .download_attachment(request(&destination), &Cancellation::new(), |progress| {
            totals.push(progress.total);
        })
        .await
        .unwrap();
    assert_eq!(outcome.bytes, bytes.len() as u64);
    assert_eq!(outcome.sha256, crate::util::sha256_hex(&bytes));
    assert_eq!(std::fs::read(&outcome.path).unwrap(), bytes);
    assert!(totals.iter().all(|total| *total == bytes.len() as u64));
    no_staging(&destination);
}

#[tokio::test]
async fn a_nonzero_declared_size_must_match_the_object_length() {
    let (directory, core, access) = paired().await;
    let mut object = attachment("session-1", "attachment-1", "mismatch.bin", vec![9; 8]);
    object.metadata_size = Some(7);
    access.host.lock().unwrap().put_attachment(object);
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn relay_expiry_and_http_failures_map_to_stable_core_errors() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.object_expires_at_unix_ms = Some(crate::util::now_unix_ms() - 1_000);
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "expired.bin",
            b"payload".to_vec(),
        ));
    }
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "expired");
    assert!(error.to_string().contains("expired") || error.code() == "expired");

    for (status, expected) in [
        (401, "unauthorized"),
        (403, "unauthorized"),
        (404, "not_found"),
        (429, "rate_limited"),
    ] {
        {
            let mut host = access.host.lock().unwrap();
            host.object_expires_at_unix_ms = None;
            host.relay_status_override = Some((
                status,
                match status {
                    401 => ErrorCode::Unauthorized,
                    403 => ErrorCode::Forbidden,
                    404 => ErrorCode::NotFound,
                    _ => ErrorCode::RateLimited,
                },
            ));
        }
        let error = core
            .download_attachment(request(&destination), &Cancellation::new(), |_| {})
            .await
            .unwrap_err();
        assert_eq!(error.code(), expected, "status {status}");
    }
    access.host.lock().unwrap().relay_status_override = None;
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn a_relay_length_mismatch_is_a_payload_digest_error_and_cleans_up() {
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        // The reference declares the full object, but Access serves a
        // shorter body.
        host.relay_truncate_to = Some(4 + 1024 * 1024 + 16 + 10);
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "partial.bin",
            vec![2u8; 2 * 1024 * 1024 + 17],
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn a_mid_stream_frame_failure_drops_staging_and_never_publishes() {
    let (directory, core, access) = paired().await;
    let bytes = vec![2u8; 2 * 1024 * 1024 + 17];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        // The last tag byte of the final frame fails authentication after
        // at least one complete frame was already staged.
        host.relay_tamper = true;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "partial.bin",
            bytes,
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let mut last_received = 0;
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |progress| {
            last_received = progress.received;
        })
        .await
        .unwrap_err();
    assert_eq!(error.code(), "security_error");
    assert!(last_received > 0, "the first frame must have been staged");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn the_host_policy_deadline_overrides_a_longer_local_limit() {
    let (directory, core, access) = paired().await;
    let bytes = vec![1u8; 2 * 1024 * 1024 + 3];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.attachment_relay_delay_ms = 5_000;
        let mut object = attachment("session-1", "attachment-1", "slow.bin", bytes);
        object.policy.idle_timeout_ms = 50;
        object.policy.overall_timeout_ms = 400;
        host.put_attachment(object);
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let started = Instant::now();
    let error = core
        .download_attachment_with_limits(
            request(&destination),
            // Local limits are far longer; the Host policy must win.
            AttachmentLimits::default(),
            &Cancellation::new(),
            |_| {},
        )
        .await
        .unwrap_err();
    assert_eq!(error.code(), "timeout");
    // The Host policy overall deadline is 400ms. Assert it was observed (a
    // lower bound) and that the call still returns promptly without pinning a
    // tight wall-clock bound: under load the scheduler can add latency, while
    // a regression that waits for the much longer local limit still exceeds
    // the generous ceiling below.
    let elapsed = started.elapsed();
    assert!(
        elapsed >= Duration::from_millis(300),
        "the Host policy deadline must abort the stream, took {elapsed:?}"
    );
    assert!(
        elapsed < Duration::from_secs(10),
        "the Host policy deadline must override the local limit, took {elapsed:?}"
    );
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn the_streamed_read_keeps_the_access_error_code() {
    let (directory, core, access) = paired().await;
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.relay_status_override = Some((404, ErrorCode::NotFound));
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "one-shot.bin",
            b"payload".to_vec(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(error.code(), "not_found");
    assert!(!error.to_string().contains("fetch failed"));
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn cancellation_during_the_object_stream_removes_staging() {
    let (directory, core, access, sink) = paired_with_sink().await;
    let bytes = vec![6u8; 1024 * 1024 + 5];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.attachment_relay_delay_ms = 200;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "cancelled.bin",
            bytes.clone(),
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let cancellation = Cancellation::new();
    let download = core.download_attachment(request(&destination), &cancellation, |_| {});
    let cancel_when_started = async {
        for _ in 0..200 {
            if access.host.lock().unwrap().relay_object_reads > 0 {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        cancellation.cancel();
    };
    let (result, ()) = tokio::join!(download, cancel_when_started);
    assert_eq!(
        result.unwrap_err().code(),
        "cancelled",
        "the object stream must observe cancellation"
    );
    assert!(files(&destination).is_empty());
    no_staging(&destination);
    let text = serde_json::to_string(&*sink.0.lock().unwrap()).unwrap();
    assert!(text.contains("\"event\":\"attachment_transfer\""));
    assert!(text.contains("download_cancel"));
}

#[tokio::test]
async fn cancellation_after_the_final_progress_callback_prevents_commit() {
    let (directory, core, access) = paired().await;
    let bytes = vec![7u8; 64 * 1024 + 3];
    {
        let mut host = access.host.lock().unwrap();
        host.attachment_streaming = true;
        host.put_attachment(attachment(
            "session-1",
            "attachment-1",
            "cancel-before-commit.bin",
            bytes,
        ));
    }
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let cancellation = Cancellation::new();
    let cancel_on_final = cancellation.clone();
    let error = core
        .download_attachment(request(&destination), &cancellation, |progress| {
            if progress.total > 0 && progress.received == progress.total {
                cancel_on_final.cancel();
            }
        })
        .await
        .unwrap_err();

    assert_eq!(error.code(), "cancelled");
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn stale_partial_staging_files_are_swept_on_the_next_download() {
    let (directory, core, access) = paired().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "sweep.txt",
        b"fresh bytes".to_vec(),
    ));
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let orphan = destination.join(".whalerein-download-orphan.part");
    std::fs::write(&orphan, b"old").unwrap();
    let file = std::fs::OpenOptions::new()
        .write(true)
        .open(&orphan)
        .unwrap();
    file.set_modified(
        std::time::SystemTime::now() - std::time::Duration::from_secs(3 * 24 * 60 * 60),
    )
    .unwrap();
    drop(file);
    let fresh = destination.join(".whalerein-download-fresh.part");
    std::fs::write(&fresh, b"new").unwrap();

    core.download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap();

    assert!(!orphan.exists(), "an old orphaned partial must be swept");
    assert!(
        fresh.exists(),
        "a recent partial is kept for a live transfer"
    );
}

fn stream_frames(key: &[u8; 32], nonce: &[u8; 7], aad: &[u8], plaintext: &[u8]) -> Vec<u8> {
    use chacha20poly1305::aead::stream::EncryptorBE32;
    let mut encryptor = EncryptorBE32::<ChaCha20Poly1305>::new(
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(key),
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(nonce),
    );
    let mut output = Vec::new();
    let mut rest = plaintext;
    while rest.len() > STREAM_FRAME_PLAINTEXT_BYTES {
        let (frame, tail) = rest.split_at(STREAM_FRAME_PLAINTEXT_BYTES);
        let sealed = encryptor
            .encrypt_next(AeadPayload { msg: frame, aad })
            .unwrap();
        output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
        output.extend_from_slice(&sealed);
        rest = tail;
    }
    let sealed = encryptor
        .encrypt_last(AeadPayload { msg: rest, aad })
        .unwrap();
    output.extend_from_slice(&(sealed.len() as u32).to_be_bytes());
    output.extend_from_slice(&sealed);
    output
}

fn stream_reader(
    key: &[u8; 32],
    nonce: &[u8; 7],
    aad: &[u8],
    frames: &[u8],
    plaintext_bytes: u64,
) -> FrameReader {
    FrameReader::new(
        key,
        nonce,
        aad.to_vec(),
        frames.len() as u64,
        plaintext_bytes,
    )
    .unwrap()
}

#[test]
fn frame_reader_reassembles_multi_frame_streams_incrementally() {
    let key = [3u8; 32];
    let nonce = [4u8; 7];
    let aad = b"attachment stream aad";
    let plaintext = vec![7u8; STREAM_FRAME_PLAINTEXT_BYTES * 2 + 17];
    let frames = stream_frames(&key, &nonce, aad, &plaintext);
    let mut reader = stream_reader(&key, &nonce, aad, &frames, plaintext.len() as u64);
    let mut emitted = Vec::new();
    let mut emitted_frames = 0usize;
    // Odd chunk sizes split frame headers and ciphertext across feeds.
    for chunk in frames.chunks(12_345) {
        reader
            .feed(chunk, &mut |frame| {
                assert!(frame.len() <= STREAM_FRAME_PLAINTEXT_BYTES);
                emitted_frames += 1;
                emitted.extend_from_slice(frame);
                Ok(())
            })
            .unwrap();
    }
    let summary = reader.finish().unwrap();
    assert_eq!(emitted, plaintext);
    assert_eq!(emitted_frames, 3);
    assert_eq!(summary.frames, 3);
    assert_eq!(summary.plaintext_bytes, plaintext.len() as u64);
    assert_eq!(
        summary.plaintext_sha256.as_slice(),
        Sha256::digest(&plaintext).as_slice()
    );
}

#[test]
fn frame_reader_accepts_an_empty_final_frame() {
    let key = [3u8; 32];
    let nonce = [4u8; 7];
    let aad = b"aad";
    let frames = stream_frames(&key, &nonce, aad, b"");
    assert_eq!(frames.len(), 4 + STREAM_FRAME_TAG_BYTES);
    let mut reader = stream_reader(&key, &nonce, aad, &frames, 0);
    reader.feed(&frames, &mut |_| Ok(())).unwrap();
    let summary = reader.finish().unwrap();
    assert_eq!(summary.plaintext_bytes, 0);
    assert_eq!(summary.frames, 1);
    assert_eq!(
        summary.plaintext_sha256.as_slice(),
        Sha256::digest(b"").as_slice()
    );
}

#[test]
fn frame_reader_rejects_a_short_non_final_frame() {
    use chacha20poly1305::aead::stream::EncryptorBE32;
    let key = [3u8; 32];
    let nonce = [4u8; 7];
    let aad = b"aad";
    let mut encryptor = EncryptorBE32::<ChaCha20Poly1305>::new(
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(&key),
        chacha20poly1305::aead::generic_array::GenericArray::from_slice(&nonce),
    );
    let first = encryptor
        .encrypt_next(AeadPayload {
            msg: b"short first frame",
            aad,
        })
        .unwrap();
    let last = encryptor
        .encrypt_last(AeadPayload { msg: b"tail", aad })
        .unwrap();
    let mut frames = Vec::new();
    for frame in [&first, &last] {
        frames.extend_from_slice(&(frame.len() as u32).to_be_bytes());
        frames.extend_from_slice(frame);
    }
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        frames.len() as u64,
        (b"short first frame".len() + b"tail".len()) as u64,
    )
    .unwrap();
    let error = reader.feed(&frames, &mut |_| Ok(())).unwrap_err();
    assert_eq!(error.code(), "security_error");
    assert!(reader.finish().is_err());
}

#[test]
fn frame_reader_rejects_truncation_trailing_bytes_and_tampering() {
    let key = [3u8; 32];
    let nonce = [4u8; 7];
    let aad = b"aad";
    let plaintext = b"hello frame stream".to_vec();
    let frames = stream_frames(&key, &nonce, aad, &plaintext);

    // A cut final frame leaves the stream unterminated even when the
    // reference declares the full ciphertext length.
    let truncated = &frames[..frames.len() - 1];
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        frames.len() as u64,
        plaintext.len() as u64,
    )
    .unwrap();
    reader.feed(truncated, &mut |_| Ok(())).unwrap();
    assert!(reader.finish().is_err());

    // Bytes after the final frame are refused even in the same feed.
    let mut trailing = frames.clone();
    trailing.push(0);
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        frames.len() as u64,
        plaintext.len() as u64,
    )
    .unwrap();
    assert!(reader.feed(&trailing, &mut |_| Ok(())).is_err());

    // A flipped tag byte fails authentication.
    let mut tampered = frames.clone();
    let last = tampered.len() - 1;
    tampered[last] ^= 1;
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        tampered.len() as u64,
        plaintext.len() as u64,
    )
    .unwrap();
    assert!(reader.feed(&tampered, &mut |_| Ok(())).is_err());

    // The declared ciphertext may not be shorter than the frame stream.
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        frames.len() as u64 - 1,
        plaintext.len() as u64,
    )
    .unwrap();
    assert!(reader.feed(&frames, &mut |_| Ok(())).is_err());
}

#[test]
fn frame_reader_rejects_invalid_lengths_and_excess_plaintext() {
    let key = [3u8; 32];
    let nonce = [4u8; 7];
    let aad = b"aad";
    let plaintext = b"hello".to_vec();
    let frames = stream_frames(&key, &nonce, aad, &plaintext);

    // Zero and oversized frame lengths are outside the STREAM profile.
    let mut reader = stream_reader(&key, &nonce, aad, &frames, plaintext.len() as u64);
    assert!(reader.feed(&[0, 0, 0, 0], &mut |_| Ok(())).is_err());
    let oversized = ((STREAM_FRAME_MAX_CIPHERTEXT_BYTES + 1) as u32)
        .to_be_bytes()
        .to_vec();
    let mut reader = FrameReader::new(
        &key,
        &nonce,
        aad.to_vec(),
        oversized.len() as u64 + STREAM_FRAME_MAX_CIPHERTEXT_BYTES as u64,
        plaintext.len() as u64,
    )
    .unwrap();
    assert!(reader.feed(&oversized, &mut |_| Ok(())).is_err());

    // A stream that decrypts to more plaintext than declared is refused
    // before anything can be committed.
    let mut reader = FrameReader::new(&key, &nonce, aad.to_vec(), frames.len() as u64, 4).unwrap();
    assert!(reader.feed(&frames, &mut |_| Ok(())).is_err());
}

#[tokio::test]
async fn metadata_is_readable_from_the_reference_alone() {
    let (_directory, core, access) = paired().await;
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "report.pdf",
        b"payload".to_vec(),
    ));
    let descriptor = core.attachment_metadata(&reference()).await.unwrap();
    assert_eq!(descriptor.name, "report.pdf");
    assert_eq!(descriptor.media_type, "application/octet-stream");
    assert_eq!(descriptor.size, 7);
    assert!(descriptor.available);
    // Metadata never consumes the object bytes or starts a transfer.
    assert_eq!(access.host.lock().unwrap().attachment_open_calls, 1);
}

#[tokio::test]
async fn metadata_rejects_nonzero_declared_size_that_disagrees_with_object_length() {
    let (_directory, core, access) = paired().await;
    let mut object = attachment(
        "session-1",
        "attachment-1",
        "mismatch.pdf",
        b"payload".to_vec(),
    );
    object.metadata_size = Some(6);
    access.host.lock().unwrap().put_attachment(object);
    let error = core.attachment_metadata(&reference()).await.unwrap_err();
    assert_eq!(error.code(), "payload_digest_mismatch");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
}

#[tokio::test]
async fn metadata_uses_object_length_when_declared_size_is_zero() {
    let (_directory, core, access) = paired().await;
    let mut object = attachment(
        "session-1",
        "attachment-1",
        "unknown.pdf",
        b"payload".to_vec(),
    );
    object.metadata_size = Some(0);
    access.host.lock().unwrap().put_attachment(object);
    let descriptor = core.attachment_metadata(&reference()).await.unwrap();
    assert_eq!(descriptor.size, 7);
}

#[tokio::test]
async fn metadata_for_a_foreign_or_missing_reference_fails_typed() {
    let (_directory, core, access) = paired().await;
    let foreign = AttachmentReference::new(
        SessionKey::new("host-2", "session-1").unwrap(),
        "attachment-1",
    );
    let error = core.attachment_metadata(&foreign).await.unwrap_err();
    assert_eq!(error.code(), "not_found");
    assert_eq!(access.host.lock().unwrap().attachment_open_calls, 0);

    let missing = AttachmentReference::new(
        SessionKey::new("host-1", "session-1").unwrap(),
        "attachment-missing",
    );
    let error = core.attachment_metadata(&missing).await.unwrap_err();
    assert_eq!(error.code(), "not_found");
}

#[tokio::test]
async fn metadata_rejects_policy_relations_that_a_download_rejects() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    // The fake Host permits the open (bytes fit its total) but reports a chunk
    // bound above that total. A download rejects this relation at admission;
    // metadata must not report the same record as available.
    let mut object = attachment(
        "session-1",
        "attachment-1",
        "report.pdf",
        b"payload".to_vec(),
    );
    object.policy.max_total_bytes = 16;
    object.policy.max_chunk_bytes = 32;
    access.host.lock().unwrap().put_attachment(object);
    let error = core.attachment_metadata(&reference()).await.unwrap_err();
    assert_eq!(error.code(), "security_error");
    let download_error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(download_error.code(), "security_error");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);

    let mut object = attachment(
        "session-1",
        "attachment-1",
        "report.pdf",
        b"payload".to_vec(),
    );
    object.policy.idle_timeout_ms = 120_000;
    object.policy.overall_timeout_ms = 120_000;
    access.host.lock().unwrap().put_attachment(object);
    let error = core.attachment_metadata(&reference()).await.unwrap_err();
    assert_eq!(error.code(), "security_error");
    let download_error = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(download_error.code(), "security_error");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn metadata_and_download_reject_the_same_unsafe_or_oversize_suggestions() {
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    let cases = vec![
        ("oversize", "x".repeat(MAX_FILENAME_BYTES + 1)),
        ("reserved", "CON".to_owned()),
        ("reserved-with-extension", "lpt1.log".to_owned()),
        ("control", "report\u{7}.pdf".to_owned()),
        ("bidi", "report\u{202e}.pdf".to_owned()),
        ("traversal", "../escape.bin".to_owned()),
        ("absolute", "/etc/passwd".to_owned()),
        ("drive", "C:\\Windows\\x.txt".to_owned()),
        ("colon", "report:stream.txt".to_owned()),
        ("trailing-dot", "trailing.".to_owned()),
        ("trailing-space", "trailing ".to_owned()),
    ];
    let mut accepted = Vec::new();
    for (case, name) in cases {
        access.host.lock().unwrap().put_attachment(attachment(
            "session-1",
            "attachment-1",
            &name,
            b"data".to_vec(),
        ));
        match core.attachment_metadata(&reference()).await {
            Ok(descriptor) => accepted.push(format!("{case}: {name:?} -> {:?}", descriptor.name)),
            Err(error) => assert_eq!(
                error.code(),
                "invalid_argument",
                "{case}: metadata must reject {name:?} with the download error: {error:?}"
            ),
        }
        let download_error = core
            .download_attachment(request(&destination), &Cancellation::new(), |_| {})
            .await
            .unwrap_err();
        assert_eq!(
            download_error.code(),
            "invalid_argument",
            "{case}: download must reject {name:?}: {download_error:?}"
        );
        assert!(
            files(&destination).is_empty(),
            "{case}: no file may be published"
        );
        no_staging(&destination);
    }
    assert!(
        accepted.is_empty(),
        "metadata must not advertise a name a download rejects: {accepted:?}"
    );
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
}

#[tokio::test]
async fn metadata_and_download_resolve_separator_suggestions_to_the_same_safe_name() {
    let (directory, core, access) = paired().await;
    let cases = [
        ("nested/report.pdf", "report.pdf"),
        ("a/b\\c.png", "c.png"),
        ("./report.pdf", "report.pdf"),
    ];
    let mut mismatches = Vec::new();
    for (index, (suggestion, expected)) in cases.into_iter().enumerate() {
        access.host.lock().unwrap().put_attachment(attachment(
            "session-1",
            "attachment-1",
            suggestion,
            vec![b'x'; index + 1],
        ));
        let descriptor = core.attachment_metadata(&reference()).await.unwrap();
        if descriptor.name != expected {
            mismatches.push(format!(
                "{suggestion:?}: metadata reported {:?}, download saves {expected:?}",
                descriptor.name
            ));
        }
        assert!(descriptor.available);
        let destination = directory.path().join(format!("downloads-{index}"));
        std::fs::create_dir(&destination).unwrap();
        let outcome = core
            .download_attachment(request(&destination), &Cancellation::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(
            outcome.name, expected,
            "{suggestion:?} must save the safe final component"
        );
        assert_eq!(outcome.path, destination.join(expected));
        assert_eq!(files(&destination), vec![expected.to_owned()]);
    }
    assert!(
        mismatches.is_empty(),
        "metadata must report the safe name a download saves: {mismatches:?}"
    );
}

#[tokio::test]
async fn metadata_and_download_preserve_benign_unicode_and_maximum_length_names() {
    let (directory, core, access) = paired().await;
    let cases = vec![
        "写真.png".to_owned(),
        "附件-📎.pdf".to_owned(),
        "release (final) [v2].bin".to_owned(),
        format!("{}.txt", "a".repeat(MAX_FILENAME_BYTES - 4)),
    ];
    for (index, name) in cases.into_iter().enumerate() {
        access.host.lock().unwrap().put_attachment(attachment(
            "session-1",
            "attachment-1",
            &name,
            vec![b'x'; index + 1],
        ));
        let descriptor = core.attachment_metadata(&reference()).await.unwrap();
        assert_eq!(descriptor.name, name);
        assert!(descriptor.available);
        let destination = directory.path().join(format!("downloads-{index}"));
        std::fs::create_dir(&destination).unwrap();
        let outcome = core
            .download_attachment(request(&destination), &Cancellation::new(), |_| {})
            .await
            .unwrap();
        assert_eq!(outcome.name, name);
        assert_eq!(descriptor.name, outcome.name);
        assert_eq!(outcome.path, destination.join(&name));
        assert_eq!(std::fs::read(&outcome.path).unwrap().len(), index + 1);
    }
}

#[tokio::test]
async fn an_unexpected_attachment_open_payload_is_a_protocol_version_error() {
    // An unrelated payload variant is a peer shape mismatch, never a security
    // decision.
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "report.pdf",
        b"payload".to_vec(),
    ));
    access.host.lock().unwrap().attachment_open_wrong_payload = true;
    let metadata = core.attachment_metadata(&reference()).await.unwrap_err();
    assert_eq!(
        metadata.code(),
        "protocol_version_incompatible",
        "metadata: {metadata}"
    );
    assert_eq!(metadata.exit_code(), 9);
    assert_eq!(metadata.action(), "upgrade");

    let download = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(
        download.code(),
        "protocol_version_incompatible",
        "download: {download}"
    );
    assert_eq!(download.exit_code(), 9);
    assert_eq!(download.action(), "upgrade");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}

#[tokio::test]
async fn an_open_attachment_result_without_metadata_is_a_protocol_version_error() {
    // An `OpenAttachmentResult` that carries no metadata body cannot be
    // interpreted and is an incomplete response shape, not a security failure.
    let (directory, core, access) = paired().await;
    let destination = directory.path().join("downloads");
    std::fs::create_dir(&destination).unwrap();
    access.host.lock().unwrap().put_attachment(attachment(
        "session-1",
        "attachment-1",
        "report.pdf",
        b"payload".to_vec(),
    ));
    access
        .host
        .lock()
        .unwrap()
        .attachment_open_missing_attachment = true;
    let metadata = core.attachment_metadata(&reference()).await.unwrap_err();
    assert_eq!(
        metadata.code(),
        "protocol_version_incompatible",
        "metadata: {metadata}"
    );
    assert_eq!(metadata.exit_code(), 9);
    assert_eq!(metadata.action(), "upgrade");

    let download = core
        .download_attachment(request(&destination), &Cancellation::new(), |_| {})
        .await
        .unwrap_err();
    assert_eq!(
        download.code(),
        "protocol_version_incompatible",
        "download: {download}"
    );
    assert_eq!(download.exit_code(), 9);
    assert_eq!(download.action(), "upgrade");
    assert_eq!(access.host.lock().unwrap().relay_object_reads, 0);
    assert!(files(&destination).is_empty());
    no_staging(&destination);
}
