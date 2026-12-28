use super::*;

#[test]
fn effective_chunk_accounts_for_base64_envelope_and_framing() {
    assert_eq!(
        effective_chunk_bytes(60 * 1024, 16 * 1024 * 1024, 24 * 1024 * 1024),
        60 * 1024
    );
    // The envelope reserves the protojson envelope and per-part framing.
    assert_eq!(effective_chunk_bytes(u64::MAX, 4096, 0), 4096 - 3072);
    // Base64 expansion: an encoded bound of 4096 leaves 2048 raw minus framing.
    assert_eq!(
        effective_chunk_bytes(u64::MAX, 0, 4096),
        (4096 - 2048) * 3 / 4 - 1024
    );
    // The smallest applicable bound wins.
    assert_eq!(effective_chunk_bytes(500, 4096, 4096), 500);
}

#[test]
fn safe_names_reject_paths_reserved_names_and_control_characters() {
    assert_eq!(safe_file_name("photo.png", false).unwrap(), "photo.png");
    assert_eq!(safe_file_name("a/b\\c.png", false).unwrap(), "c.png");
    for unsafe_name in [
        "/etc/passwd",
        "C:\\Windows\\x.txt",
        "..",
        ".",
        "a/../b",
        "CON",
        "con.txt",
        "CONIN$",
        "CONOUT$",
        "LPT1.log",
        "COM¹",
        "COM².txt",
        "COM³",
        "LPT¹",
        "LPT².log",
        "LPT³",
        "a\u{7f}b",
        "a:b",
        "trailing.",
        "trailing ",
    ] {
        assert!(
            safe_file_name(unsafe_name, false).is_err(),
            "{unsafe_name:?} must not become a local name"
        );
    }
    assert!(safe_file_name("a/b", true).is_err());
    assert!(safe_file_name(".hidden", false).is_ok());
    assert!(safe_file_name(&"a".repeat(MAX_FILENAME_BYTES + 1), false).is_err());
}

#[test]
fn attachment_reference_accepts_host_scoped_handle_and_rejects_more() {
    let session = || SessionKey::new("host-1", "session-1").unwrap();
    // A Host-scoped opaque handle carries host/authority/instance/session/
    // device scope plus the native reference, so the full bound must fit.
    let reference = AttachmentReference::new(session(), "a".repeat(2048));
    assert!(reference.validate().is_ok());
    let oversized = AttachmentReference::new(session(), "a".repeat(2049));
    assert!(oversized.validate().is_err());
    // The wider occurrence identity still cannot carry the AAD separator.
    let ambiguous = AttachmentReference::new(session(), format!("{}|x", "a".repeat(2000)));
    assert!(ambiguous.validate().is_err());
}

#[test]
fn safe_names_reject_bidi_and_zero_width_format_characters() {
    // Every bidi control and zero-width format character in the contract's
    // rejected set, in both the suggestion and explicit-name paths.
    let mut rejected = vec![
        '\u{061c}', '\u{200b}', '\u{200c}', '\u{200d}', '\u{200e}', '\u{200f}', '\u{202a}',
        '\u{202b}', '\u{202c}', '\u{202d}', '\u{202e}', '\u{2066}', '\u{2067}', '\u{2068}',
        '\u{2069}', '\u{feff}',
    ];
    rejected.dedup();
    for character in rejected {
        let suggested = format!("report{character}.txt");
        assert!(
            safe_file_name(&suggested, false).is_err(),
            "suggested name with U+{:04X} must be rejected",
            character as u32
        );
        assert!(
            safe_file_name(&suggested, true).is_err(),
            "explicit name with U+{:04X} must be rejected",
            character as u32
        );
    }
    // Ordinary wide and combining characters stay valid.
    assert_eq!(
        safe_file_name("写真\u{301}.png", false).unwrap(),
        "写真\u{301}.png"
    );
}

#[tokio::test]
async fn download_slot_release_wakes_eligible_waiter_behind_stricter_waiter() {
    let downloads = Arc::new(Downloads::new());
    let cancel = Cancellation::new();
    let _slot1 = downloads.acquire(1, &cancel).await.unwrap();
    let slot2 = downloads.acquire(2, &cancel).await.unwrap();

    // First waiter requires active < 1 (cannot proceed while _slot1 is held).
    let d_low = Arc::clone(&downloads);
    let c_low = cancel.clone();
    let low = tokio::spawn(async move { d_low.acquire(1, &c_low).await });

    // Yield so `low` registers on `notify` before `high`.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    // Second waiter only requires active < 2 (eligible as soon as slot2 drops).
    let d_high = Arc::clone(&downloads);
    let c_high = cancel.clone();
    let high = tokio::spawn(async move { d_high.acquire(2, &c_high).await });

    for _ in 0..8 {
        tokio::task::yield_now().await;
    }

    drop(slot2);

    let result = tokio::time::timeout(Duration::from_millis(200), high).await;
    cancel.cancel();
    let _ = low.await;
    assert!(
        result.is_ok(),
        "eligible download waiter starved behind stricter waiter on notify_one"
    );
    assert!(result.unwrap().unwrap().is_ok());
}

#[test]
fn no_overwrite_commit_falls_back_when_hard_links_are_unsupported() {
    let directory = tempfile::tempdir().unwrap();
    let accept_sync = |_: &Path| Ok(());
    let mut staging = StagingFile::create(directory.path()).unwrap();
    staging.write_all(b"fallback bytes").unwrap();
    let target = directory.path().join("final.bin");
    let committed = staging
        .commit_with(
            &target,
            false,
            |_, _| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            accept_sync,
        )
        .unwrap();
    assert_eq!(committed, target);
    assert_eq!(std::fs::read(&target).unwrap(), b"fallback bytes");
    assert!(!directory.path().read_dir().unwrap().any(|entry| entry
        .unwrap()
        .file_name()
        .to_string_lossy()
        .starts_with(".whalerein-download-")));

    // The fallback keeps no-overwrite semantics for an existing target.
    std::fs::write(&target, b"existing").unwrap();
    let mut staging = StagingFile::create(directory.path()).unwrap();
    staging.write_all(b"new").unwrap();
    let error = staging
        .commit_with(
            &target,
            false,
            |_, _| Err(std::io::Error::from(std::io::ErrorKind::Unsupported)),
            accept_sync,
        )
        .unwrap_err();
    assert_eq!(error.code(), "conflict");
    assert_eq!(std::fs::read(&target).unwrap(), b"existing");
    assert!(!directory.path().join("new").exists());
}

#[test]
fn commit_propagates_a_directory_sync_failure() {
    let directory = tempfile::tempdir().unwrap();
    let target = directory.path().join("final.bin");
    let mut staging = StagingFile::create(directory.path()).unwrap();
    staging.write_all(b"durable?").unwrap();
    let error = staging
        .commit_with(&target, false, link_file, |_| {
            Err(CoreError::Internal(
                "attachment directory fsync failed".into(),
            ))
        })
        .unwrap_err();
    assert_eq!(error.code(), "internal");
    assert!(error.to_string().contains("fsync"));
}

#[test]
fn save_error_codes_are_stable_and_path_free() {
    let cases = [
        (std::io::ErrorKind::PermissionDenied, "permission_denied"),
        (std::io::ErrorKind::StorageFull, "disk_full"),
        (std::io::ErrorKind::AlreadyExists, "collision"),
        (std::io::ErrorKind::NotFound, "destination_missing"),
        (std::io::ErrorKind::Other, "save_failed"),
    ];
    for (kind, code) in cases {
        let error = std::io::Error::from(kind);
        assert_eq!(save_error_code(&error), code);
        let mapped = save_error(&error);
        assert!(!mapped.to_string().contains("attachment path"));
    }
}

#[test]
fn staging_failure_removes_only_its_own_temporary_file() {
    let directory = tempfile::tempdir().unwrap();
    let sibling = directory.path().join("existing.bin");
    std::fs::write(&sibling, b"keep").unwrap();
    let mut staging = StagingFile::create(directory.path()).unwrap();
    staging.write_all(b"partial").unwrap();
    staging.file.take();
    let error = staging.write_all(b"more").unwrap_err();
    assert_eq!(error.code(), "internal");
    drop(staging);
    assert_eq!(std::fs::read(&sibling).unwrap(), b"keep");
    assert!(std::fs::read_dir(directory.path()).unwrap().all(|entry| {
        !entry
            .unwrap()
            .file_name()
            .to_string_lossy()
            .starts_with(".whalerein-download-")
    }));
}

#[test]
fn limits_reject_invalid_relations() {
    let limits = AttachmentLimits {
        max_concurrent: 0,
        ..AttachmentLimits::default()
    };
    assert!(limits.validate().is_err());
    let limits = AttachmentLimits::default();
    let limits = AttachmentLimits {
        idle_timeout: limits.overall_timeout + Duration::from_secs(1),
        ..limits
    };
    assert!(limits.validate().is_err());
}

fn metadata_reference() -> AttachmentReference {
    AttachmentReference::new(
        crate::api::SessionKey::new("host-1", "session-1").unwrap(),
        "attach-1",
    )
}

fn valid_metadata() -> whalerein_proto::AttachmentMetadata {
    let policy = whalerein_proto::AttachmentPolicy {
        max_total_bytes: 1024,
        max_chunk_bytes: 64,
        max_concurrent: 1,
        idle_timeout_ms: 1,
        overall_timeout_ms: 2,
    };
    let object = whalerein_proto::AttachmentObject {
        object: Some(whalerein_proto::PayloadReference {
            object_id: "object-1".into(),
            ..Default::default()
        }),
        key: vec![1; 32],
        nonce: vec![2; 7],
        plaintext_sha256: vec![3; 32],
        plaintext_bytes: 10,
    };
    whalerein_proto::AttachmentMetadata {
        session: Some(whalerein_proto::SessionKey {
            host_id: "host-1".into(),
            session_id: "session-1".into(),
        }),
        attachment_ref: "attach-1".into(),
        media_type: "image/png".into(),
        name: "photo.png".into(),
        size: 10,
        policy: Some(policy),
        transfer_id: String::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        object: Some(object),
    }
}

#[test]
#[allow(clippy::type_complexity)]
fn metadata_validation_rejects_each_malformed_field() {
    let reference = metadata_reference();
    validate_metadata(&valid_metadata(), &reference).unwrap();

    let cases: Vec<(&str, Box<dyn Fn(&mut whalerein_proto::AttachmentMetadata)>)> = vec![
        ("missing its session", Box::new(|m| m.session = None)),
        (
            "does not match the requested scope",
            Box::new(|m| m.session.as_mut().unwrap().host_id = "host-2".into()),
        ),
        (
            "does not match the requested scope",
            Box::new(|m| m.session.as_mut().unwrap().session_id = "session-2".into()),
        ),
        (
            "does not match the requested scope",
            Box::new(|m| m.attachment_ref = "attach-2".into()),
        ),
        (
            "media type from the Host is invalid",
            Box::new(|m| m.media_type.clear()),
        ),
        (
            "media type from the Host is invalid",
            Box::new(|m| m.media_type = "x".repeat(257)),
        ),
        (
            "display name from the Host is invalid",
            Box::new(|m| m.name = "x".repeat(513)),
        ),
        (
            "object from the Host is missing",
            Box::new(|m| m.object = None),
        ),
        (
            "object key material is invalid",
            Box::new(|m| {
                m.object.as_mut().unwrap().key.pop();
            }),
        ),
        (
            "object key material is invalid",
            Box::new(|m| {
                m.object.as_mut().unwrap().nonce.pop();
            }),
        ),
        (
            "object digest is invalid",
            Box::new(|m| {
                m.object.as_mut().unwrap().plaintext_sha256.pop();
            }),
        ),
        (
            "object reference is missing",
            Box::new(|m| {
                m.object.as_mut().unwrap().object = None;
            }),
        ),
        (
            "transfer expiry is missing",
            Box::new(|m| m.expires_at_unix_ms = 0),
        ),
        ("policy is missing", Box::new(|m| m.policy = None)),
        (
            "policy from the Host is invalid",
            Box::new(|m| m.policy.as_mut().unwrap().max_chunk_bytes = 0),
        ),
        (
            "policy from the Host is invalid",
            Box::new(|m| m.policy.as_mut().unwrap().max_concurrent = 0),
        ),
        (
            "policy from the Host is invalid",
            Box::new(|m| m.policy.as_mut().unwrap().idle_timeout_ms = 0),
        ),
        (
            "policy from the Host is invalid",
            Box::new(|m| m.policy.as_mut().unwrap().overall_timeout_ms = 0),
        ),
    ];
    for (expected, mutate) in cases {
        let mut metadata = valid_metadata();
        mutate(&mut metadata);
        let error = validate_metadata(&metadata, &reference).unwrap_err();
        assert!(
            matches!(&error, CoreError::Security(message) if message.contains(expected)),
            "{expected}: {error:?}"
        );
    }

    let mut expired = valid_metadata();
    expired.expires_at_unix_ms = crate::util::now_unix_ms() - 1;
    let error = validate_metadata(&expired, &reference).unwrap_err();
    assert!(matches!(
        &error,
        CoreError::Api {
            code: Some(ErrorCode::Expired),
            ..
        }
    ));
}

#[test]
fn metadata_validation_rejects_a_chunk_budget_above_its_total() {
    let reference = metadata_reference();
    let mut metadata = valid_metadata();
    let policy = metadata.policy.as_mut().unwrap();
    policy.max_total_bytes = 32;
    policy.max_chunk_bytes = 64;
    policy.idle_timeout_ms = 1;
    policy.overall_timeout_ms = 2;
    let error = validate_metadata(&metadata, &reference).unwrap_err();
    assert!(
        matches!(&error, CoreError::Security(message) if message.contains("chunk exceeds its total")),
        "chunk above total: {error:?}"
    );
}

#[test]
fn metadata_validation_rejects_an_idle_timeout_at_or_above_its_overall_timeout() {
    let reference = metadata_reference();
    let mut metadata = valid_metadata();
    let policy = metadata.policy.as_mut().unwrap();
    policy.idle_timeout_ms = 2;
    policy.overall_timeout_ms = 2;
    let error = validate_metadata(&metadata, &reference).unwrap_err();
    assert!(
        matches!(&error, CoreError::Security(message) if message.contains("idle timeout must be below its overall timeout")),
        "idle at overall: {error:?}"
    );
}

#[test]
fn metadata_validation_rejects_a_host_total_below_the_object_size() {
    let reference = metadata_reference();
    let mut metadata = valid_metadata();
    let policy = metadata.policy.as_mut().unwrap();
    policy.max_total_bytes = 9; // object.plaintext_bytes is 10
    policy.max_chunk_bytes = 9;
    let error = validate_metadata(&metadata, &reference).unwrap_err();
    assert!(
        matches!(
            &error,
            CoreError::Api {
                code: Some(ErrorCode::PayloadTooLarge),
                ..
            }
        ),
        "size above Host total: {error:?}"
    );
}

#[test]
fn metadata_validation_accepts_legacy_twelve_byte_nonce_but_no_other_length() {
    let reference = metadata_reference();
    for nonce_len in [7usize, 12] {
        let mut metadata = valid_metadata();
        metadata.object.as_mut().unwrap().nonce = vec![2; nonce_len];
        validate_metadata(&metadata, &reference).unwrap();
    }
    for nonce_len in [0usize, 6, 11, 13, 16] {
        let mut metadata = valid_metadata();
        metadata.object.as_mut().unwrap().nonce = vec![2; nonce_len];
        let error = validate_metadata(&metadata, &reference).unwrap_err();
        assert!(
            matches!(&error, CoreError::Security(message) if message.contains("key material is invalid")),
            "nonce length {nonce_len}: {error:?}"
        );
    }
}

#[test]
fn metadata_validation_rejects_nonzero_declared_size_that_disagrees_with_object_length() {
    let reference = metadata_reference();
    let mut metadata = valid_metadata();
    metadata.size = 9; // object.plaintext_bytes is 10
    let error = validate_metadata(&metadata, &reference).unwrap_err();
    assert!(
        matches!(
            &error,
            CoreError::Api {
                code: Some(ErrorCode::PayloadDigestMismatch),
                message,
            } if message.contains("declared size") && message.contains("plaintext")
        ),
        "nonzero size mismatch = {error:?}"
    );
    // Zero means the Host could not report a native byte count; the object's
    // plaintext length remains authoritative.
    metadata.size = 0;
    validate_metadata(&metadata, &reference).unwrap();
    metadata.size = 10;
    validate_metadata(&metadata, &reference).unwrap();
}

fn legacy_v2_vector() -> (String, Vec<u8>, Vec<u8>, Vec<u8>, Vec<u8>, u64) {
    let raw = include_str!("../../../../proto/v1/testdata/attachment_stream_v4.json");
    let document: serde_json::Value = serde_json::from_str(raw).unwrap();
    let legacy = &document["legacy_v2"];
    (
        legacy["attachment_ref"].as_str().unwrap().to_owned(),
        hex::decode(legacy["plaintext_hex"].as_str().unwrap()).unwrap(),
        hex::decode(legacy["key_hex"].as_str().unwrap()).unwrap(),
        hex::decode(legacy["nonce_hex"].as_str().unwrap()).unwrap(),
        hex::decode(legacy["ciphertext_hex"].as_str().unwrap()).unwrap(),
        legacy["plaintext_bytes"].as_u64().unwrap(),
    )
}

#[test]
fn legacy_v2_decoder_accepts_golden_vector_and_rejects_bad_aad_length_or_tag() {
    let (attachment_ref, plaintext, key, nonce, ciphertext, plaintext_bytes) = legacy_v2_vector();
    assert_eq!(nonce.len(), 12);
    assert_eq!(ciphertext.len() as u64, plaintext_bytes + 16);
    assert_eq!(
        attachment_legacy_aad(&attachment_ref, plaintext_bytes),
        b"whalerein/attachment/v2|attachment-legacy-1|37"
    );
    let decoded = decode_legacy_attachment_object(
        &key,
        &nonce,
        &attachment_ref,
        &ciphertext,
        plaintext_bytes,
    )
    .unwrap();
    assert_eq!(decoded, plaintext);

    let wrong_ref = decode_legacy_attachment_object(
        &key,
        &nonce,
        "attachment-legacy-2",
        &ciphertext,
        plaintext_bytes,
    )
    .unwrap_err();
    assert!(
        matches!(&wrong_ref, CoreError::Security(message) if message.contains("authentication failed")),
        "attachment_ref must be bound into the v2 AAD: {wrong_ref:?}"
    );

    let mut wrong_key = key.clone();
    wrong_key[0] ^= 1;
    let wrong_key = decode_legacy_attachment_object(
        &wrong_key,
        &nonce,
        &attachment_ref,
        &ciphertext,
        plaintext_bytes,
    )
    .unwrap_err();
    assert!(matches!(
        &wrong_key,
        CoreError::Security(message) if message.contains("authentication failed")
    ));

    let mut tampered = ciphertext.clone();
    *tampered.last_mut().unwrap() ^= 1;
    let tampered =
        decode_legacy_attachment_object(&key, &nonce, &attachment_ref, &tampered, plaintext_bytes)
            .unwrap_err();
    assert!(matches!(
        &tampered,
        CoreError::Security(message) if message.contains("authentication failed")
    ));

    let mut truncated = ciphertext.clone();
    truncated.pop();
    let truncated =
        decode_legacy_attachment_object(&key, &nonce, &attachment_ref, &truncated, plaintext_bytes)
            .unwrap_err();
    assert!(
        matches!(&truncated, CoreError::Api { code: Some(ErrorCode::PayloadDigestMismatch), message } if message.contains("truncated")),
        "short record must be a digest/length failure: {truncated:?}"
    );

    let mut trailing = ciphertext.clone();
    trailing.push(0);
    let trailing =
        decode_legacy_attachment_object(&key, &nonce, &attachment_ref, &trailing, plaintext_bytes)
            .unwrap_err();
    assert!(
        matches!(&trailing, CoreError::Api { code: Some(ErrorCode::PayloadDigestMismatch), message } if message.contains("trailing")),
        "trailing bytes must be a digest/length failure: {trailing:?}"
    );

    // The declared plaintext length is part of the v2 AAD. Extending the
    // ciphertext so the length check passes still fails authentication.
    let mut extended = ciphertext.clone();
    extended.push(0);
    let length_bound = decode_legacy_attachment_object(
        &key,
        &nonce,
        &attachment_ref,
        &extended,
        plaintext_bytes + 1,
    )
    .unwrap_err();
    assert!(
        matches!(&length_bound, CoreError::Security(message) if message.contains("authentication failed")),
        "plaintext_bytes must be bound into the v2 AAD: {length_bound:?}"
    );

    let short_nonce = decode_legacy_attachment_object(
        &key,
        &nonce[..11],
        &attachment_ref,
        &ciphertext,
        plaintext_bytes,
    )
    .unwrap_err();
    assert!(matches!(
        &short_nonce,
        CoreError::Security(message) if message.contains("nonce is invalid")
    ));
    let short_key = decode_legacy_attachment_object(
        &key[..31],
        &nonce,
        &attachment_ref,
        &ciphertext,
        plaintext_bytes,
    )
    .unwrap_err();
    assert!(matches!(
        &short_key,
        CoreError::Security(message) if message.contains("key is invalid")
    ));
}

#[test]
fn attachment_extensions_cover_each_supported_media_type() {
    for (media_type, extension) in [
        ("image/png", "png"),
        ("image/jpeg", "jpg"),
        ("image/webp", "webp"),
        ("image/gif", "gif"),
        ("image/svg+xml", "svg"),
        ("application/pdf", "pdf"),
        ("text/plain", "txt"),
        ("application/octet-stream", "bin"),
    ] {
        assert_eq!(attachment_extension(media_type), extension);
        assert_eq!(
            default_attachment_name(media_type),
            format!("attachment.{extension}")
        );
    }
}

#[test]
fn frame_reader_rejects_incomplete_key_material_and_empty_objects() {
    let aad = attachment_stream_aad(&[1; 7], 10);
    assert!(matches!(
        FrameReader::new(&[1; 31], &[1; 7], aad.clone(), 10, 10),
        Err(CoreError::Security(message)) if message.contains("key is invalid")
    ));
    assert!(matches!(
        FrameReader::new(&[1; 32], &[1; 6], aad.clone(), 10, 10),
        Err(CoreError::Security(message)) if message.contains("nonce is invalid")
    ));
    assert!(FrameReader::new(&[1; 32], &[1; 7], aad, 0, 0).is_err());
}
