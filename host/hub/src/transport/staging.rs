//! Session-scoped staging for local file attachments.
//!
//! `SendMessage.uploaded_files` and `SendMessage.inline_files` are decrypted by
//! the Host before the prompt is delivered, so an Agent receives an absolute
//! path instead of bytes. Every staged file lives below
//! `<hub_data>/staging/<session_id>/`:
//!
//! * the staging root and each session directory are owner-only (`0700`);
//! * each staged file is created with `create_new` and mode `0600`, so a
//!   pre-existing symlink or file can never be followed or overwritten;
//! * the file name is a UUID derived from the file content plus a sanitized
//!   display name, so a client-supplied name cannot escape the session
//!   directory and a retried send stages the exact same path (the operation
//!   digest binds staged paths, so a retry must be byte-identical).
//!
//! Cleanup: a startup sweep removes everything a previous process left behind
//! (the state lock proves no other writer is alive), a periodic sweep removes
//! session directories past their TTL, and deleting a conversation removes its
//! own directory.
//!
//! Privacy: this module never logs. A staged name or path is user content, so
//! only counts are reported to the caller.

use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};

use crate::StagedFile;

/// How long a session staging directory may survive without being removed by a
/// conversation deletion. The periodic attachment maintenance reaps older
/// directories so a crashed session cannot accumulate files forever.
pub const DEFAULT_TTL_MS: i64 = 24 * 60 * 60 * 1000;

/// Longest display name kept in a staged file name.
/// Maximum UTF-8 byte length of the sanitized display portion of a staged file
/// name. With the 37-byte `<uuid>-` prefix this stays well below the 255-byte
/// `NAME_MAX` limit on POSIX and Windows filesystems even for multi-byte UTF-8.
const MAX_STAGED_NAME_BYTES: usize = 120;
const MAX_PRESERVED_EXT_BYTES: usize = 16;

/// Content-addressed UUID used as the staged file name prefix.
fn content_uuid(bytes: &[u8]) -> uuid::Uuid {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    let mut content = [0u8; 16];
    content.copy_from_slice(&digest[..16]);
    uuid::Uuid::from_bytes(content)
}

/// Root of every staged attachment for one Hub data directory.
pub fn staging_root(hub_data: &Path) -> PathBuf {
    hub_data.join("staging")
}

/// Stage one decrypted or inline file for a session.
///
/// `media_type` and `name` are display metadata from the client and are
/// sanitized here; they are never used as a path.
pub fn stage_bytes(
    hub_data: &Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> io::Result<StagedFile> {
    let session = validate_session_segment(session_id)?;
    ensure_private_directory(&staging_root(hub_data))?;
    let session_dir = staging_root(hub_data).join(session);
    ensure_private_directory(&session_dir)?;
    let display_name = sanitize_name(name);
    // The UUID is derived from the content, not the clock: a retry of the same
    // SendMessage must produce the same staged path because the path is part of
    // the durable operation digest. Two identical files may share one path;
    // they are byte-identical, so nothing is lost.
    let file_name = format!("{}-{display_name}", content_uuid(bytes).simple());
    let path = session_dir.join(&file_name);
    let mut options = fs::File::options();
    options.create_new(true).write(true);
    // SEC: staged files hold user content and must never be world-readable,
    // even with a permissive umask.
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt as _;
        options.mode(0o600);
    }
    let mut file = match options.open(&path) {
        Ok(file) => file,
        // A retried send resolves the same content to the same path. Rewrite
        // the existing regular file instead of failing the retry; a symlink or
        // any other file type is refused so staging never follows or clobbers
        // something it did not create.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let metadata = fs::symlink_metadata(&path)?;
            if metadata.file_type().is_symlink() || !metadata.is_file() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "staged path is not a regular file",
                ));
            }
            fs::File::options().write(true).truncate(true).open(&path)?
        }
        Err(error) => return Err(error),
    };
    file.write_all(bytes)?;
    file.sync_all()?;
    drop(file);
    Ok(StagedFile {
        path: path.to_string_lossy().into_owned(),
        media_type: sanitize_media_type(media_type),
        name: display_name,
    })
}

/// Remove one session's staged files. Returns the number of files removed.
pub fn remove_session(hub_data: &Path, session_id: &str) -> usize {
    let Ok(session) = validate_session_segment(session_id) else {
        return 0;
    };
    let directory = staging_root(hub_data).join(session);
    remove_directory(&directory)
}

/// Remove every staged file left by a previous Host process.
///
/// A live Host holds the state lock, so at startup every entry below the
/// staging root is a crash leftover. Returns the number of session directories
/// removed.
pub fn cleanup_startup(hub_data: &Path) -> usize {
    sweep(hub_data, None)
}

/// Remove session staging directories idle for longer than `ttl_ms`.
///
/// Returns the number of session directories removed.
pub fn cleanup_stale(hub_data: &Path, now_unix_ms: i64, ttl_ms: i64) -> usize {
    let cutoff = now_unix_ms.saturating_sub(ttl_ms.max(0));
    sweep(hub_data, Some(cutoff))
}

/// Sanitize one client-supplied display name into a single safe path segment.
///
/// The result is always non-empty, never exceeds `MAX_STAGED_NAME_BYTES` UTF-8
/// bytes (preserving a short file extension when truncating), and never
/// contains a separator, control character or NUL byte.
pub fn sanitize_name(name: &str) -> String {
    let leaf = name.rsplit(['/', '\\']).next().unwrap_or(name).trim();
    let mut cleaned = String::with_capacity(leaf.len());
    for character in leaf.chars() {
        if character.is_control() || character == '\0' || character == '/' || character == '\\' {
            // A control character or separator cannot be part of a staged
            // file name; replace it instead of dropping the whole part.
            cleaned.push('_');
        } else {
            cleaned.push(character);
        }
    }
    let trimmed = cleaned.trim_matches(|character| character == '.' || character == ' ');
    if trimmed.is_empty() {
        return "file".into();
    }
    if trimmed.len() <= MAX_STAGED_NAME_BYTES {
        return trimmed.to_owned();
    }
    let (stem, ext) = match trimmed.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty()
                && !ext.is_empty()
                && ext.len() <= MAX_PRESERVED_EXT_BYTES =>
        {
            (stem, Some(ext))
        }
        _ => (trimmed, None),
    };
    let reserved = ext.map_or(0, |ext| ext.len() + 1);
    let stem_budget = MAX_STAGED_NAME_BYTES.saturating_sub(reserved);
    let clipped_stem = truncate_utf8_bytes(stem, stem_budget)
        .trim_end_matches(|character| character == '.' || character == ' ');
    let final_name = match (clipped_stem.is_empty(), ext) {
        (true, Some(ext)) => format!("file.{ext}"),
        (true, None) => "file".into(),
        (false, Some(ext)) => format!("{clipped_stem}.{ext}"),
        (false, None) => clipped_stem.to_owned(),
    };
    final_name
}

fn truncate_utf8_bytes(text: &str, max_bytes: usize) -> &str {
    if text.len() <= max_bytes {
        return text;
    }
    let mut end = 0;
    for (idx, ch) in text.char_indices() {
        let next = idx + ch.len_utf8();
        if next > max_bytes {
            break;
        }
        end = next;
    }
    &text[..end]
}

/// Sanitize one client-supplied media type for the Agent adapter.
pub fn sanitize_media_type(media_type: &str) -> String {
    let trimmed = media_type.trim();
    let valid = !trimmed.is_empty()
        && trimmed.len() <= 255
        && trimmed.contains('/')
        && trimmed
            .chars()
            .all(|character| character.is_ascii() && !character.is_ascii_control());
    if valid {
        trimmed.to_owned()
    } else {
        "application/octet-stream".into()
    }
}

/// Validate one session directory segment. Public session ids are opaque Host
/// hex aliases; rejecting anything else keeps a crafted wire value from
/// escaping the staging root.
pub fn validate_session_segment(session_id: &str) -> io::Result<&str> {
    let valid = !session_id.is_empty()
        && session_id.len() <= 128
        && !session_id.starts_with('.')
        && session_id
            .chars()
            .all(|character| character.is_ascii_alphanumeric() || matches!(character, '-' | '_'));
    if valid {
        Ok(session_id)
    } else {
        Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "invalid staging session id",
        ))
    }
}

fn ensure_private_directory(path: &Path) -> io::Result<()> {
    match fs::symlink_metadata(path) {
        Ok(metadata) => {
            if metadata.file_type().is_symlink() || !metadata.is_dir() {
                return Err(io::Error::new(
                    io::ErrorKind::InvalidInput,
                    "staging path is not a directory",
                ));
            }
            return Ok(());
        }
        Err(error) if error.kind() == io::ErrorKind::NotFound => {}
        Err(error) => return Err(error),
    }
    match fs::create_dir(path) {
        Ok(()) => {
            #[cfg(unix)]
            {
                use std::os::unix::fs::PermissionsExt as _;
                fs::set_permissions(path, fs::Permissions::from_mode(0o700))?;
            }
            Ok(())
        }
        // A concurrent staging call may have created the directory first.
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => Ok(()),
        Err(error) => Err(error),
    }
}

fn sweep(hub_data: &Path, stale_older_than_unix_ms: Option<i64>) -> usize {
    let root = staging_root(hub_data);
    let Ok(entries) = fs::read_dir(&root) else {
        return 0;
    };
    let mut removed = 0;
    for entry in entries.flatten() {
        let Ok(file_type) = entry.file_type() else {
            continue;
        };
        // Only directories are reaped; a stray file is harmless and remains
        // for the operator to inspect.
        if !file_type.is_dir() {
            continue;
        }
        if let Some(cutoff) = stale_older_than_unix_ms {
            let Ok(metadata) = entry.metadata() else {
                continue;
            };
            let Ok(modified) = metadata.modified() else {
                continue;
            };
            let modified_ms = modified
                .duration_since(std::time::UNIX_EPOCH)
                .map(|duration| duration.as_millis() as i64)
                .unwrap_or(i64::MAX);
            if modified_ms > cutoff {
                continue;
            }
        }
        if remove_directory(&entry.path()) > 0 || !entry.path().exists() {
            removed += 1;
        }
    }
    removed
}

fn remove_directory(path: &Path) -> usize {
    let Ok(metadata) = fs::symlink_metadata(path) else {
        return 0;
    };
    if metadata.file_type().is_symlink() {
        // Never traverse a symlink: remove the link itself only.
        return usize::from(fs::remove_file(path).is_ok());
    }
    if !metadata.is_dir() {
        return 0;
    }
    let files = fs::read_dir(path)
        .map(|entries| {
            entries
                .flatten()
                .filter(|entry| entry.file_type().is_ok_and(|kind| kind.is_file()))
                .count()
        })
        .unwrap_or(0);
    if fs::remove_dir_all(path).is_ok() {
        files
    } else {
        0
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn hub_data() -> tempfile::TempDir {
        tempfile::tempdir().unwrap()
    }

    const SESSION: &str = "0123456789abcdef0123456789abcdef";

    #[test]
    fn stages_one_private_file_below_the_session_directory() {
        let data = hub_data();
        let staged =
            stage_bytes(data.path(), SESSION, "notes.txt", "text/plain", b"hello").unwrap();
        assert_eq!(staged.media_type, "text/plain");
        assert_eq!(staged.name, "notes.txt");
        let path = PathBuf::from(&staged.path);
        assert_eq!(fs::read(&path).unwrap(), b"hello");
        let session_dir = staging_root(data.path()).join(SESSION);
        assert_eq!(path.parent().unwrap(), session_dir);
        assert!(path
            .file_name()
            .unwrap()
            .to_string_lossy()
            .ends_with("-notes.txt"));
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let mode = fs::metadata(&path).unwrap().permissions().mode() & 0o777;
            assert_eq!(mode, 0o600, "staged files must be owner-only");
            let dir_mode = fs::metadata(&session_dir).unwrap().permissions().mode() & 0o777;
            assert_eq!(dir_mode, 0o700, "session staging dirs must be owner-only");
        }
    }

    #[test]
    fn repeated_staging_is_idempotent_and_content_addressed() {
        let data = hub_data();
        // A retried send resolves byte-identical content to the same path, so
        // the durable operation digest cannot drift between attempts.
        let first = stage_bytes(data.path(), SESSION, "same.txt", "text/plain", b"a").unwrap();
        let again = stage_bytes(data.path(), SESSION, "same.txt", "text/plain", b"a").unwrap();
        assert_eq!(first.path, again.path);
        assert_eq!(fs::read(&first.path).unwrap(), b"a");
        // Different content never reuses another file's path.
        let second = stage_bytes(data.path(), SESSION, "same.txt", "text/plain", b"b").unwrap();
        assert_ne!(first.path, second.path);
        assert_eq!(fs::read(&second.path).unwrap(), b"b");
        // The same content under a different display name is a different file
        // (both names are meaningful to the Agent).
        let renamed = stage_bytes(data.path(), SESSION, "other.txt", "text/plain", b"a").unwrap();
        assert_ne!(first.path, renamed.path);
    }

    #[test]
    fn staged_names_cannot_escape_the_session_directory() {
        let data = hub_data();
        for raw in [
            "../../etc/passwd",
            "..\\..\\windows\\system32\\cmd.exe",
            "dir/sub/file.txt",
            "with\ncontrol.txt",
            "bad\0name.txt",
            "",
            "..",
        ] {
            let staged = stage_bytes(data.path(), SESSION, raw, "text/plain", b"x").unwrap();
            let path = PathBuf::from(&staged.path);
            assert_eq!(
                path.parent().unwrap(),
                staging_root(data.path()).join(SESSION)
            );
            assert!(!staged.name.contains('/'));
            assert!(!staged.name.contains('\\'));
            assert!(!staged.name.contains('\n'));
            assert!(!staged.name.is_empty());
        }
    }

    #[test]
    fn long_names_are_truncated_and_media_types_are_fenced() {
        let data = hub_data();
        let staged = stage_bytes(
            data.path(),
            SESSION,
            &format!("{}.pdf", "n".repeat(400)),
            "text/plain; charset=utf-8",
            b"x",
        )
        .unwrap();
        assert!(staged.name.len() <= MAX_STAGED_NAME_BYTES);
        assert!(staged.name.ends_with(".pdf"));
        assert_eq!(staged.media_type, "text/plain; charset=utf-8");

        let multibyte = stage_bytes(
            data.path(),
            SESSION,
            &format!("{}.json", "\u{6587}".repeat(100)),
            "application/json",
            b"{}",
        )
        .unwrap();
        assert!(multibyte.name.len() <= MAX_STAGED_NAME_BYTES);
        assert!(multibyte.name.ends_with(".json"));
        assert!(Path::new(&multibyte.path).is_file());

        let fallback =
            stage_bytes(data.path(), SESSION, "a.bin", "not a media type", b"x").unwrap();
        assert_eq!(fallback.media_type, "application/octet-stream");
        let empty = stage_bytes(data.path(), SESSION, "a.bin", "", b"x").unwrap();
        assert_eq!(empty.media_type, "application/octet-stream");
        assert_eq!(sanitize_media_type(" text/plain\n"), "text/plain");
        assert_eq!(
            sanitize_media_type("text/plain\u{0}"),
            "application/octet-stream"
        );
    }

    #[test]
    fn rejects_session_ids_that_are_not_one_safe_segment() {
        let data = hub_data();
        for session in [
            "",
            ".",
            "..",
            "a/b",
            "a\\b",
            "../escape",
            "with space",
            "a\0b",
        ] {
            assert!(
                stage_bytes(data.path(), session, "a.txt", "text/plain", b"x").is_err(),
                "{session:?} must be rejected"
            );
        }
        assert!(validate_session_segment(SESSION).is_ok());
        assert!(validate_session_segment("session-with_underscore").is_ok());
    }

    #[cfg(unix)]
    #[test]
    fn a_symlinked_session_directory_is_never_followed() {
        let data = hub_data();
        let outside = tempfile::tempdir().unwrap();
        let root = staging_root(data.path());
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(SESSION)).unwrap();
        assert!(stage_bytes(data.path(), SESSION, "a.txt", "text/plain", b"x").is_err());
        assert!(
            fs::read_dir(outside.path()).unwrap().next().is_none(),
            "nothing may be written through the symlink"
        );
    }

    #[cfg(unix)]
    #[test]
    fn removing_a_session_removes_a_symlink_without_following_it() {
        let data = hub_data();
        let outside = tempfile::tempdir().unwrap();
        let root = staging_root(data.path());
        fs::create_dir_all(&root).unwrap();
        std::os::unix::fs::symlink(outside.path(), root.join(SESSION)).unwrap();
        assert_eq!(remove_session(data.path(), SESSION), 1);
        assert!(!root.join(SESSION).exists());
        assert!(outside.path().is_dir(), "the link target is untouched");
    }

    #[test]
    fn removing_one_session_leaves_other_sessions_alone() {
        let data = hub_data();
        let first = stage_bytes(data.path(), SESSION, "a.txt", "text/plain", b"a").unwrap();
        let other = "fedcba9876543210fedcba9876543210";
        let second = stage_bytes(data.path(), other, "b.txt", "text/plain", b"b").unwrap();
        assert_eq!(remove_session(data.path(), SESSION), 1);
        assert!(!PathBuf::from(first.path).exists());
        assert!(PathBuf::from(second.path).exists());
        assert_eq!(remove_session(data.path(), SESSION), 0);
        assert_eq!(remove_session(data.path(), "../escape"), 0);
    }

    #[test]
    fn startup_cleanup_removes_every_previous_session_directory() {
        let data = hub_data();
        stage_bytes(data.path(), SESSION, "a.txt", "text/plain", b"a").unwrap();
        stage_bytes(
            data.path(),
            "fedcba9876543210fedcba9876543210",
            "b.txt",
            "text/plain",
            b"b",
        )
        .unwrap();
        let stray = staging_root(data.path()).join("stray.txt");
        fs::write(&stray, b"x").unwrap();
        assert_eq!(cleanup_startup(data.path()), 2);
        assert!(fs::read_dir(staging_root(data.path()))
            .unwrap()
            .flatten()
            .all(|entry| !entry.file_type().unwrap().is_dir()));
        assert!(stray.exists(), "only session directories are reaped");
    }

    #[test]
    fn stale_cleanup_keeps_a_live_session_directory() {
        let data = hub_data();
        stage_bytes(data.path(), SESSION, "a.txt", "text/plain", b"a").unwrap();
        let now = crate::util::now_unix_ms();
        assert_eq!(cleanup_stale(data.path(), now, DEFAULT_TTL_MS), 0);
        assert_eq!(
            cleanup_stale(data.path(), now + DEFAULT_TTL_MS + 60_000, DEFAULT_TTL_MS),
            1
        );
        assert!(!staging_root(data.path()).join(SESSION).exists());
        // A missing staging root is not an error.
        assert_eq!(
            cleanup_stale(&data.path().join("absent"), now, DEFAULT_TTL_MS),
            0
        );
        assert_eq!(cleanup_startup(&data.path().join("absent")), 0);
    }

    #[test]
    fn a_regular_file_at_the_session_path_is_not_replaced() {
        let data = hub_data();
        let root = staging_root(data.path());
        fs::create_dir_all(&root).unwrap();
        fs::write(root.join(SESSION), b"file").unwrap();
        assert!(stage_bytes(data.path(), SESSION, "a.txt", "text/plain", b"x").is_err());
        assert_eq!(fs::read(root.join(SESSION)).unwrap(), b"file");
    }
}
