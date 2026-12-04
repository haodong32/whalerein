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
        "LPT1.log",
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
