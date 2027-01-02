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

use std::collections::HashMap;
use std::fs;
use std::io::{self, Write};
use std::path::{Path, PathBuf};
use std::sync::{Mutex, OnceLock};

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

/// Content-addressed UUID used as the staged file name prefix, derived from a
/// full SHA-256 plaintext digest. `None` when the digest is not 32 bytes.
fn content_uuid_from_digest(digest: &[u8]) -> Option<uuid::Uuid> {
    let digest: [u8; 32] = digest.try_into().ok()?;
    let mut content = [0u8; 16];
    content.copy_from_slice(&digest[..16]);
    Some(uuid::Uuid::from_bytes(content))
}

/// Content-addressed UUID used as the staged file name prefix.
#[cfg(test)]
fn content_uuid(bytes: &[u8]) -> uuid::Uuid {
    use sha2::Digest as _;
    let digest = sha2::Sha256::digest(bytes);
    content_uuid_from_digest(&digest).expect("SHA-256 digest is 32 bytes")
}

/// Deterministic staged file name and sanitized display name shared by
/// `stage_bytes` and `preview_staged_file`.
fn staged_file_name(uuid: uuid::Uuid, name: &str) -> (String, String) {
    let display_name = sanitize_name(name);
    (format!("{}-{display_name}", uuid.simple()), display_name)
}

/// Reconstruct the exact `StagedFile` metadata `stage_bytes` would produce for
/// one already-digested plaintext, without creating directories or writing
/// bytes.
///
/// Used only to prove the legacy N-1 journal digest of an attachment send
/// before resolution fetches anything from the relay. The path, display name
/// and media type rules are shared with `stage_bytes`, so a preview always
/// names the same file a real staging run would.
pub(crate) fn preview_staged_file(
    hub_data: &Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    plaintext_sha256: &[u8],
) -> Option<StagedFile> {
    let session = validate_session_segment(session_id).ok()?;
    let uuid = content_uuid_from_digest(plaintext_sha256)?;
    let (file_name, display_name) = staged_file_name(uuid, name);
    let path = staging_root(hub_data).join(session).join(&file_name);
    Some(StagedFile {
        path: path.to_string_lossy().into_owned(),
        media_type: sanitize_media_type(media_type),
        name: display_name,
    })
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
    stage_bytes_with_creation(hub_data, session_id, name, media_type, bytes)
        .map(|(staged, _)| staged)
}

/// Stage one file and report whether this call created the content-addressed
/// path (`hard_link` / atomic create succeeded) instead of reusing or
/// atomically replacing an existing staged file.
fn stage_bytes_with_creation(
    hub_data: &Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> io::Result<(StagedFile, bool)> {
    use sha2::Digest as _;

    let session = validate_session_segment(session_id)?;
    ensure_private_directory(&staging_root(hub_data))?;
    let session_dir = staging_root(hub_data).join(session);
    ensure_private_directory(&session_dir)?;
    // The UUID is derived from the content, not the clock: a retry of the same
    // SendMessage must produce the same staged path because the path is part of
    // the durable operation digest. Two identical files may share one path;
    // they are byte-identical, so nothing is lost.
    let expected_digest: [u8; 32] = sha2::Sha256::digest(bytes).into();
    let uuid = content_uuid_from_digest(&expected_digest).expect("SHA-256 digest is 32 bytes");
    let (file_name, display_name) = staged_file_name(uuid, name);
    let path = session_dir.join(&file_name);
    let staged = StagedFile {
        path: path.to_string_lossy().into_owned(),
        media_type: sanitize_media_type(media_type),
        name: display_name,
    };

    // Fast path: if the content-addressed regular file already exists with
    // identical length and SHA-256 digest, reuse it untouched without
    // truncating or rewriting in place (an Agent from an earlier send may hold
    // an open reader handle to it). Symlinks and non-regular files are refused.
    if let Some(matches) =
        inspect_existing_staged_file(&path, bytes.len() as u64, &expected_digest)?
    {
        if matches {
            return Ok((staged, false));
        }
    }

    // Write the full content into a unique sibling temp file (`create_new`,
    // mode `0600`), sync it, and publish via `hard_link` (preserving exact
    // creator semantics) or atomic `rename` (preserving any already-open
    // reader file descriptors on the replaced inode).
    let mut tmp = StagedTempFile::create_and_write(&session_dir, bytes)?;
    match fs::hard_link(&tmp.path, &path) {
        Ok(()) => {
            // `tmp` drop removes the temporary hard link.
            Ok((staged, true))
        }
        Err(error) if error.kind() == io::ErrorKind::AlreadyExists => {
            let existing =
                inspect_existing_staged_file(&path, bytes.len() as u64, &expected_digest)?;
            if existing == Some(true) {
                return Ok((staged, false));
            }
            fs::rename(&tmp.path, &path)?;
            tmp.disarm();
            Ok((staged, existing.is_none()))
        }
        Err(_) => {
            // Filesystems such as exFAT and SMB do not implement hard links.
            // Check whether a target already exists (refusing symlinks/dirs)
            // and publish atomically via rename.
            match inspect_existing_staged_file(&path, bytes.len() as u64, &expected_digest)? {
                Some(true) => Ok((staged, false)),
                Some(false) => {
                    fs::rename(&tmp.path, &path)?;
                    tmp.disarm();
                    Ok((staged, false))
                }
                None => {
                    fs::rename(&tmp.path, &path)?;
                    tmp.disarm();
                    Ok((staged, true))
                }
            }
        }
    }
}

/// Inspect `path` without following symlinks.
///
/// Returns `Ok(None)` if `path` does not exist, `Err(InvalidInput)` if it is a
/// symlink or non-regular file, `Ok(Some(true))` if it is a regular file whose
/// length and SHA-256 digest match, or `Ok(Some(false))` if it is a regular
/// file with different/incomplete content.
fn inspect_existing_staged_file(
    path: &Path,
    expected_len: u64,
    expected_digest: &[u8; 32],
) -> io::Result<Option<bool>> {
    use io::Read as _;
    use sha2::Digest as _;

    let metadata = match fs::symlink_metadata(path) {
        Ok(metadata) => metadata,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    if metadata.file_type().is_symlink() || !metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged path is not a regular file",
        ));
    }
    if metadata.len() != expected_len {
        return Ok(Some(false));
    }
    let mut file = match fs::File::open(path) {
        Ok(file) => file,
        Err(error) if error.kind() == io::ErrorKind::NotFound => return Ok(None),
        Err(error) => return Err(error),
    };
    let opened_metadata = file.metadata()?;
    if !opened_metadata.is_file() {
        return Err(io::Error::new(
            io::ErrorKind::InvalidInput,
            "staged path is not a regular file",
        ));
    }
    #[cfg(unix)]
    {
        use std::os::unix::fs::MetadataExt as _;
        if opened_metadata.dev() != metadata.dev() || opened_metadata.ino() != metadata.ino() {
            return Ok(Some(false));
        }
    }
    let mut hasher = sha2::Sha256::new();
    let mut buffer = [0u8; 16 * 1024];
    let mut total = 0u64;
    loop {
        let count = file.read(&mut buffer)?;
        if count == 0 {
            break;
        }
        total += count as u64;
        if total > expected_len {
            return Ok(Some(false));
        }
        hasher.update(&buffer[..count]);
    }
    Ok(Some(
        total == expected_len && hasher.finalize().as_slice() == expected_digest.as_slice(),
    ))
}

struct StagedTempFile {
    path: PathBuf,
    armed: bool,
}

impl StagedTempFile {
    fn create_and_write(session_dir: &Path, bytes: &[u8]) -> io::Result<Self> {
        use std::sync::atomic::{AtomicU64, Ordering};
        static NEXT_TEMP_ID: AtomicU64 = AtomicU64::new(1);

        let id = NEXT_TEMP_ID.fetch_add(1, Ordering::Relaxed);
        let pid = std::process::id();
        let path = session_dir.join(format!(".tmp-{pid}-{id}"));
        let mut options = fs::File::options();
        options.create_new(true).write(true);
        // SEC: staged files hold user content and must never be world-readable,
        // even with a permissive umask.
        #[cfg(unix)]
        {
            use std::os::unix::fs::OpenOptionsExt as _;
            options.mode(0o600);
        }
        let mut file = options.open(&path)?;
        let guard = Self { path, armed: true };
        file.write_all(bytes)?;
        file.sync_all()?;
        drop(file);
        Ok(guard)
    }

    fn disarm(&mut self) {
        self.armed = false;
    }
}

impl Drop for StagedTempFile {
    fn drop(&mut self) {
        if self.armed {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// In-flight ownership of one content-addressed staged path.
#[derive(Default)]
struct StagedPathOwners {
    /// Resolutions that staged this path and have not committed or failed yet.
    active: usize,
    /// At least one resolution that staged this path was accepted/dispatched.
    committed: bool,
    /// The file already existed before any tracked resolution staged it (an
    /// earlier successful send, possibly from a previous Host process).
    preexisting: bool,
}

fn staged_path_owners() -> &'static Mutex<HashMap<PathBuf, StagedPathOwners>> {
    static OWNERS: OnceLock<Mutex<HashMap<PathBuf, StagedPathOwners>>> = OnceLock::new();
    OWNERS.get_or_init(|| Mutex::new(HashMap::new()))
}

fn lock_staged_path_owners() -> std::sync::MutexGuard<'static, HashMap<PathBuf, StagedPathOwners>> {
    staged_path_owners()
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
}

/// Test support: number of active (not yet committed or failed) owners of one
/// staged path, or `None` when no ownership is registered for it. This is only
/// observable inside the crate's tests so the router-level concurrency tests
/// can prove two resolutions actually share one staged path instead of
/// inferring it from the single-owner behavior.
#[cfg(test)]
pub(crate) fn staged_path_active_owners(path: &Path) -> Option<usize> {
    lock_staged_path_owners()
        .get(path)
        .map(|entry| entry.active)
}

/// Ownership lease for one staged file produced by [`stage_bytes_owned`].
///
/// A resolution holds one lease per staged file: committing it records that a
/// send was accepted and now owns the file; dropping it releases the
/// resolution's ownership, removing the file only when no other in-flight or
/// committed owner shares the content-addressed path. This makes cleanup safe
/// for two overlapping sends of identical bytes/name: a failed resolution can
/// never delete the staged file of a concurrent successful send.
pub(crate) struct StagedFileLease {
    path: PathBuf,
    released: bool,
}

impl StagedFileLease {
    /// The send was accepted: keep the staged file for the Agent even if
    /// another resolution of the same path fails later.
    pub(crate) fn commit(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let mut owners = lock_staged_path_owners();
        if let Some(entry) = owners.get_mut(&self.path) {
            entry.committed = true;
            entry.active = entry.active.saturating_sub(1);
            if entry.active == 0 {
                // The successful delivery owns the file until the session
                // staging TTL / conversation deletion sweeps it.
                owners.remove(&self.path);
            }
        }
    }
}

impl Drop for StagedFileLease {
    fn drop(&mut self) {
        if self.released {
            return;
        }
        self.released = true;
        let remove = {
            let mut owners = lock_staged_path_owners();
            match owners.get_mut(&self.path) {
                Some(entry) => {
                    entry.active = entry.active.saturating_sub(1);
                    if entry.active == 0 {
                        let remove = !entry.committed && !entry.preexisting;
                        owners.remove(&self.path);
                        remove
                    } else {
                        false
                    }
                }
                None => false,
            }
        };
        if remove {
            let _ = fs::remove_file(&self.path);
        }
    }
}

/// Stage one decrypted or inline file and register shared ownership of its
/// content-addressed path. The caller must commit the returned lease when its
/// send is accepted; dropping it on failure cleans up only files that no
/// concurrent or earlier successful send still owns.
pub(crate) fn stage_bytes_owned(
    hub_data: &Path,
    session_id: &str,
    name: &str,
    media_type: &str,
    bytes: &[u8],
) -> io::Result<(StagedFile, StagedFileLease)> {
    let (staged, created) =
        stage_bytes_with_creation(hub_data, session_id, name, media_type, bytes)?;
    let path = PathBuf::from(&staged.path);
    let lease = {
        let mut owners = lock_staged_path_owners();
        let entry = owners
            .entry(path.clone())
            .or_insert_with(|| StagedPathOwners {
                active: 0,
                committed: false,
                preexisting: !created,
            });
        // If this call created the file, it is not pre-existing even when a
        // concurrent non-creator registered the path first.
        if created {
            entry.preexisting = false;
        }
        entry.active += 1;
        StagedFileLease {
            path,
            released: false,
        }
    };
    Ok((staged, lease))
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
    let trimmed = cleaned.trim_matches(['.', ' ']);
    if trimmed.is_empty() {
        return "file".into();
    }
    if trimmed.len() <= MAX_STAGED_NAME_BYTES {
        return trimmed.to_owned();
    }
    let (stem, ext) = match trimmed.rsplit_once('.') {
        Some((stem, ext))
            if !stem.is_empty() && !ext.is_empty() && ext.len() <= MAX_PRESERVED_EXT_BYTES =>
        {
            (stem, Some(ext))
        }
        _ => (trimmed, None),
    };
    let reserved = ext.map_or(0, |ext| ext.len() + 1);
    let stem_budget = MAX_STAGED_NAME_BYTES.saturating_sub(reserved);
    let clipped_stem = truncate_utf8_bytes(stem, stem_budget).trim_end_matches(['.', ' ']);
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

    // -----------------------------------------------------------------------
    // direct multi-owner ownership semantics of `STAGED_PATH_OWNERS`.
    // -----------------------------------------------------------------------

    #[test]
    fn bp135_two_failing_owners_remove_the_shared_file_only_on_the_last_release() {
        let data = hub_data();
        let (first, first_lease) =
            stage_bytes_owned(data.path(), SESSION, "shared.txt", "text/plain", b"same").unwrap();
        let (second, second_lease) =
            stage_bytes_owned(data.path(), SESSION, "shared.txt", "text/plain", b"same").unwrap();
        assert_eq!(first.path, second.path);
        let path = PathBuf::from(&first.path);
        assert_eq!(
            staged_path_active_owners(&path),
            Some(2),
            "both resolutions must be registered as active owners of the shared path"
        );

        // First failing owner releases: one owner is still active, so the file
        // the other resolution staged must remain.
        drop(first_lease);
        assert!(
            path.exists(),
            "the first failing owner must not remove a file another owner still holds"
        );
        assert_eq!(staged_path_active_owners(&path), Some(1));
        assert_eq!(fs::read(&path).unwrap(), b"same");

        // Last failing owner releases: no owner committed and the path was
        // created by this process, so the file is cleaned up.
        drop(second_lease);
        assert!(
            !path.exists(),
            "the shared staged file must be removed once the last failing owner releases"
        );
        assert_eq!(staged_path_active_owners(&path), None);
    }

    #[test]
    fn bp135_a_committed_owner_keeps_the_shared_file_after_a_failing_owner_releases() {
        for commit_first in [true, false] {
            let data = hub_data();
            let (first, first_lease) =
                stage_bytes_owned(data.path(), SESSION, "shared.txt", "text/plain", b"same")
                    .unwrap();
            let (second, mut second_lease) =
                stage_bytes_owned(data.path(), SESSION, "shared.txt", "text/plain", b"same")
                    .unwrap();
            assert_eq!(first.path, second.path);
            let path = PathBuf::from(&first.path);
            assert_eq!(staged_path_active_owners(&path), Some(2));

            if commit_first {
                // Accepted owner commits while the failing owner still holds a
                // lease, then the failing owner releases.
                second_lease.commit();
                assert_eq!(
                    staged_path_active_owners(&path),
                    Some(1),
                    "commit releases only the committing owner's lease"
                );
                drop(first_lease);
            } else {
                // Failing owner releases first: the committed flag is not set
                // yet, but the other owner is still active.
                drop(first_lease);
                assert!(path.exists());
                assert_eq!(staged_path_active_owners(&path), Some(1));
                second_lease.commit();
            }

            assert!(
                path.exists(),
                "a committed owner must keep the shared staged file (commit_first={commit_first})"
            );
            assert_eq!(fs::read(&path).unwrap(), b"same");
            assert_eq!(
                staged_path_active_owners(&path),
                None,
                "a committed path leaves the in-flight ownership registry"
            );
        }
    }

    #[test]
    fn bp135_a_preexisting_orphan_survives_a_failed_owned_staging_and_leaves_no_registry_entry() {
        let data = hub_data();
        // A file this process did not create: either an earlier Host process's
        // crash leftover or a previous successful send already swept from the
        // registry. A failing duplicate must not delete it.
        let earlier = stage_bytes(
            data.path(),
            SESSION,
            "orphan.txt",
            "text/plain",
            b"from before",
        )
        .unwrap();
        let (again, lease) = stage_bytes_owned(
            data.path(),
            SESSION,
            "orphan.txt",
            "text/plain",
            b"from before",
        )
        .unwrap();
        assert_eq!(again.path, earlier.path);
        let path = PathBuf::from(&earlier.path);
        assert_eq!(staged_path_active_owners(&path), Some(1));

        drop(lease);
        assert!(
            path.exists(),
            "a pre-existing staged file must be left to the TTL/session sweeps"
        );
        assert_eq!(fs::read(&path).unwrap(), b"from before");
        assert_eq!(
            staged_path_active_owners(&path),
            None,
            "the failing resolution's registry entry is released even though the file stays"
        );
    }

    #[test]
    fn bp135_a_creator_clears_a_preexisting_mark_registered_by_a_racing_non_creator() {
        let data = hub_data();
        let bytes = b"raced creation";
        let expected = staging_root(data.path()).join(SESSION).join(format!(
            "{}-{}",
            content_uuid(bytes).simple(),
            sanitize_name("race.txt")
        ));
        // Simulate the interleaving where a non-creator (which lost
        // `create_new`) registers the path as pre-existing before the creator
        // records its ownership.
        let non_creator = {
            let mut owners = lock_staged_path_owners();
            owners.insert(
                expected.clone(),
                StagedPathOwners {
                    active: 1,
                    committed: false,
                    preexisting: true,
                },
            );
            StagedFileLease {
                path: expected.clone(),
                released: false,
            }
        };
        let (staged, creator) =
            stage_bytes_owned(data.path(), SESSION, "race.txt", "text/plain", bytes).unwrap();
        assert_eq!(Path::new(&staged.path), expected.as_path());
        assert_eq!(staged_path_active_owners(&expected), Some(2));

        // The non-creator fails first: marked pre-existing, so it leaves the
        // file while the creator's ownership remains.
        drop(non_creator);
        assert!(expected.exists());
        assert_eq!(staged_path_active_owners(&expected), Some(1));
        // The creator fails last: the creator cleared the pre-existing mark
        // when it registered, so no owner remains and the file is removed.
        drop(creator);
        assert!(
            !expected.exists(),
            "a path created by this process must be cleaned up when its last owner fails"
        );
        assert_eq!(staged_path_active_owners(&expected), None);
    }

    #[test]
    fn bp135_concurrent_owners_share_one_path_and_cleanup_waits_for_the_last_release() {
        for iteration in 0..16 {
            let data = hub_data();
            let bytes = b"concurrently staged identical bytes";
            let name = format!("concurrent-{iteration}.txt");
            let (sender, receiver) = std::sync::mpsc::channel();
            std::thread::scope(|scope| {
                for _ in 0..2 {
                    let sender = sender.clone();
                    let data_path = data.path();
                    let name = name.as_str();
                    scope.spawn(move || {
                        // Both threads enter `stage_bytes_owned` together so
                        // `create_new` vs `AlreadyExists` really races.
                        let staged =
                            stage_bytes_owned(data_path, SESSION, name, "text/plain", bytes)
                                .unwrap();
                        sender.send(staged).unwrap();
                    });
                }
            });
            drop(sender);
            let (first, first_lease) = receiver.recv().unwrap();
            let (second, second_lease) = receiver.recv().unwrap();
            assert_eq!(
                first.path, second.path,
                "identical bytes/name must share one content-addressed staged path"
            );
            let path = PathBuf::from(&first.path);
            assert_eq!(
                staged_path_active_owners(&path),
                Some(2),
                "iteration {iteration}: both concurrent resolutions must be registered owners"
            );
            assert_eq!(fs::read(&path).unwrap(), bytes);

            drop(first_lease);
            assert!(
                path.exists(),
                "iteration {iteration}: the first failing owner must leave the file for the other"
            );
            assert_eq!(staged_path_active_owners(&path), Some(1));
            drop(second_lease);
            assert!(
                !path.exists(),
                "iteration {iteration}: the last failing owner must remove the shared file"
            );
            assert_eq!(staged_path_active_owners(&path), None);
        }
    }

    #[test]
    fn bug80_restaging_identical_bytes_never_truncates_open_reader_handle() {
        use std::sync::atomic::{AtomicBool, Ordering};
        use std::sync::Arc;

        let data = hub_data();
        let bytes = vec![0x5au8; 4 * 1024 * 1024];
        let (staged, mut initial_lease) = stage_bytes_owned(
            data.path(),
            SESSION,
            "payload.bin",
            "application/octet-stream",
            &bytes,
        )
        .unwrap();
        initial_lease.commit();
        let path = PathBuf::from(&staged.path);

        let reader = fs::File::open(&path).unwrap();
        let stop = Arc::new(AtomicBool::new(false));
        let saw_truncation = Arc::new(AtomicBool::new(false));

        let reader_stop = Arc::clone(&stop);
        let reader_saw = Arc::clone(&saw_truncation);
        let expected_len = bytes.len() as u64;

        std::thread::scope(|scope| {
            let reader_handle = scope.spawn(move || {
                while !reader_stop.load(Ordering::Relaxed) {
                    let len = reader.metadata().unwrap().len();
                    if len != expected_len {
                        reader_saw.store(true, Ordering::SeqCst);
                        break;
                    }
                }
            });

            for _ in 0..8 {
                let (restaged, mut lease) = stage_bytes_owned(
                    data.path(),
                    SESSION,
                    "payload.bin",
                    "application/octet-stream",
                    &bytes,
                )
                .unwrap();
                assert_eq!(restaged.path, staged.path);
                lease.commit();
                if saw_truncation.load(Ordering::SeqCst) {
                    break;
                }
            }

            stop.store(true, Ordering::SeqCst);
            reader_handle.join().unwrap();
        });

        assert!(
            !saw_truncation.load(Ordering::SeqCst),
            "restaging identical bytes truncated the open reader's file in place"
        );
    }

    #[test]
    fn bug80_corrupted_preexisting_file_is_atomically_replaced_without_truncating_open_reader() {
        use std::io::Read as _;

        let data = hub_data();
        let bytes = vec![0x3cu8; 64 * 1024];
        let (staged, mut lease) = stage_bytes_owned(
            data.path(),
            SESSION,
            "repair.bin",
            "application/octet-stream",
            &bytes,
        )
        .unwrap();
        lease.commit();
        let path = PathBuf::from(&staged.path);

        // Simulate a corrupted/stale regular file at the content-addressed path
        // while a prior reader still holds an open handle to that inode.
        let stale = b"stale-corrupted-bytes";
        fs::write(&path, stale).unwrap();
        let mut old_reader = fs::File::open(&path).unwrap();

        let (repaired, mut repaired_lease) = stage_bytes_owned(
            data.path(),
            SESSION,
            "repair.bin",
            "application/octet-stream",
            &bytes,
        )
        .unwrap();
        assert_eq!(repaired.path, staged.path);
        repaired_lease.commit();

        // The already-open handle on the old inode was never truncated in place.
        let mut old_contents = Vec::new();
        old_reader.read_to_end(&mut old_contents).unwrap();
        assert_eq!(old_contents, stale);

        // Fresh opens atomically see the repaired content, and no temp files remain.
        assert_eq!(fs::read(&path).unwrap(), bytes);
        let session_dir = staging_root(data.path()).join(SESSION);
        let entries: Vec<_> = fs::read_dir(&session_dir)
            .unwrap()
            .map(|e| e.unwrap().file_name().to_string_lossy().into_owned())
            .collect();
        assert_eq!(entries.len(), 1, "no leftover .tmp-* files: {entries:?}");
    }
}
