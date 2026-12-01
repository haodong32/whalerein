//! Authorized, verified attachment downloads.
//!
//! One transfer opens a Host-owned attachment occurrence, fetches the single
//! encrypted relay object through Access, verifies the declared length and
//! SHA-256 outside the transcript cache, then publishes a local file only after
//! a successful atomic commit. A fresh transfer always starts at offset zero; a
//! deliberate retry is a new transfer.
//!
//! Nothing here reads or writes conversation history or the transcript cache.
//! Byte reservations, concurrency slots and timeouts are process-local and are
//! released when the transfer ends, including on cancellation or failure.

use std::io::Write;
use std::path::{Path, PathBuf};
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::stream::DecryptorBE32;
use chacha20poly1305::aead::{Aead as _, Payload as AeadPayload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit as _, Nonce};
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use whalerein_proto::{
    request_payload, response_payload, ErrorCode, IdKind, OpenAttachment, OpenAttachmentResult,
    RequestPayload, ResponsePayload,
};

use crate::access::RelayObjectStreamError;
use crate::api::{Cancellation, Core, CoreError, CoreResult};
use crate::diagnostics::journal::DiagnosticKind;
use crate::session::SessionKey;

/// Fixed protojson envelope reserved by Access around an encrypted result.
pub(crate) const RESULT_ENVELOPE_OVERHEAD_BYTES: u64 = 2048;
/// Per-part framing reserved by the Host when it derives a raw allowance.
pub(crate) const RESULT_FRAMING_OVERHEAD_BYTES: u64 = 1024;
/// Local logical envelope ceiling (the packaged default profile).
const LOCAL_ENVELOPE_BYTES: u64 = crate::access::transport::MESSAGE_BYTES as u64;
/// Local encoded HTTPS result ceiling, including proto3 JSON/base64 growth.
const LOCAL_RESULT_MAX_BYTES: u64 = 24 * 1024 * 1024;
const DEFAULT_CONCURRENT: usize = 4;
const DEFAULT_RESERVED_BYTES: u64 = 32 * 1024 * 1024;
const DEFAULT_IDLE_TIMEOUT: Duration = Duration::from_secs(30);
const DEFAULT_OVERALL_TIMEOUT: Duration = Duration::from_secs(120);
const MAX_FILENAME_BYTES: usize = 255;
const MAX_SUGGESTION_BYTES: usize = 512;
const STAGING_ATTEMPTS: usize = 16;

/// How one attachment download is bounded locally.
///
/// Zero byte limits mean "no additional local cap"; the Host-declared
/// attachment policy still applies. Timeouts and the reservation ceiling are
/// always enforced.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentLimits {
    pub max_total_bytes: u64,
    pub max_chunk_bytes: u32,
    pub max_concurrent: usize,
    pub max_reserved_bytes: u64,
    pub idle_timeout: Duration,
    pub overall_timeout: Duration,
}

impl Default for AttachmentLimits {
    fn default() -> Self {
        Self {
            max_total_bytes: 0,
            max_chunk_bytes: 0,
            max_concurrent: DEFAULT_CONCURRENT,
            max_reserved_bytes: DEFAULT_RESERVED_BYTES,
            idle_timeout: DEFAULT_IDLE_TIMEOUT,
            overall_timeout: DEFAULT_OVERALL_TIMEOUT,
        }
    }
}

impl AttachmentLimits {
    fn validate(&self) -> CoreResult<()> {
        if self.max_concurrent == 0
            || self.max_reserved_bytes == 0
            || self.idle_timeout.is_zero()
            || self.overall_timeout.is_zero()
        {
            return Err(CoreError::InvalidInput(
                "attachment download limits must be positive".into(),
            ));
        }
        if self.idle_timeout > self.overall_timeout {
            return Err(CoreError::InvalidInput(
                "attachment idle timeout must not exceed the overall timeout".into(),
            ));
        }
        Ok(())
    }
}

/// One committed attachment occurrence in a Host-qualified session.
///
/// `attachment_ref` is opaque Source evidence from a history page or live
/// message. It is not a path, digest or authorization token.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentReference {
    pub session: SessionKey,
    pub attachment_ref: String,
}

impl AttachmentReference {
    pub fn new(session: SessionKey, attachment_ref: impl Into<String>) -> Self {
        Self {
            session,
            attachment_ref: attachment_ref.into(),
        }
    }

    fn validate(&self) -> CoreResult<()> {
        if self.session.host_id.trim().is_empty() || self.session.session_id.is_empty() {
            return Err(CoreError::InvalidInput(
                "attachment session identity is missing".into(),
            ));
        }
        whalerein_proto::validate_id(IdKind::Attachment, &self.attachment_ref)
            .map_err(|_| CoreError::InvalidInput("attachment reference is invalid".into()))?;
        Ok(())
    }
}

/// Where and how to save one verified attachment.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct DownloadRequest {
    pub reference: AttachmentReference,
    /// Existing directory that owns the final file and any staging data.
    pub destination: PathBuf,
    /// Explicit safe name. When absent the Source display name is validated as
    /// a suggestion.
    pub file_name: Option<String>,
    /// Replace an existing final file atomically. Without it a collision
    /// preserves the existing bytes.
    pub overwrite: bool,
}

impl DownloadRequest {
    pub fn new(reference: AttachmentReference, destination: impl Into<PathBuf>) -> Self {
        Self {
            reference,
            destination: destination.into(),
            file_name: None,
            overwrite: false,
        }
    }

    pub fn file_name(mut self, name: impl Into<String>) -> Self {
        self.file_name = Some(name.into());
        self
    }

    pub fn overwrite(mut self, overwrite: bool) -> Self {
        self.overwrite = overwrite;
        self
    }
}

/// Bounded transfer progress for the CLI stderr stream.
///
/// The first event declares the authoritative total with `received == 0` and
/// the last event is emitted only after verification and a successful commit.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadProgress {
    pub received: u64,
    pub total: u64,
}

/// One verified local save. Presented only after the final name is visible.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct DownloadOutcome {
    pub path: PathBuf,
    pub name: String,
    pub bytes: u64,
    pub sha256: String,
    pub media_type: String,
    pub verified: bool,
}

/// Effective bounds after combining the Host policy, local limits and the
/// directional encoded transport/result allowance.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
struct EffectivePolicy {
    total: u64,
    chunk: u32,
    concurrent: usize,
    idle: Duration,
    overall: Duration,
}

impl EffectivePolicy {
    fn resolve(
        policy: &whalerein_proto::AttachmentPolicy,
        limits: &AttachmentLimits,
    ) -> CoreResult<Self> {
        if policy.max_chunk_bytes == 0
            || policy.max_concurrent == 0
            || policy.idle_timeout_ms == 0
            || policy.overall_timeout_ms == 0
        {
            return Err(CoreError::Security(
                "attachment policy from the Host is invalid".into(),
            ));
        }
        if policy.max_total_bytes > 0 && u64::from(policy.max_chunk_bytes) > policy.max_total_bytes
        {
            return Err(CoreError::Security(
                "attachment policy chunk exceeds its total".into(),
            ));
        }
        if policy.idle_timeout_ms >= policy.overall_timeout_ms {
            return Err(CoreError::Security(
                "attachment policy idle timeout must be below its overall timeout".into(),
            ));
        }
        let total = min_positive(policy.max_total_bytes, limits.max_total_bytes).unwrap_or(0);
        let chunk_ceiling = min_positive(
            u64::from(policy.max_chunk_bytes),
            u64::from(limits.max_chunk_bytes),
        )
        .unwrap_or(u64::from(policy.max_chunk_bytes));
        let mut chunk =
            effective_chunk_bytes(chunk_ceiling, LOCAL_ENVELOPE_BYTES, LOCAL_RESULT_MAX_BYTES);
        if total > 0 {
            chunk = chunk.min(total);
        }
        if chunk == 0 {
            return Err(payload_too_large("attachment chunk budget is exhausted"));
        }
        let concurrent = usize::try_from(
            min_positive(
                u64::from(policy.max_concurrent),
                limits.max_concurrent as u64,
            )
            .unwrap_or(u64::from(policy.max_concurrent)),
        )
        .unwrap_or(1)
        .max(1);
        let idle = duration_from_ms(
            min_positive(
                u64::from(policy.idle_timeout_ms),
                duration_ms(limits.idle_timeout),
            )
            .unwrap_or(u64::from(policy.idle_timeout_ms)),
        );
        let overall = duration_from_ms(
            min_positive(
                u64::from(policy.overall_timeout_ms),
                duration_ms(limits.overall_timeout),
            )
            .unwrap_or(u64::from(policy.overall_timeout_ms)),
        );
        Ok(Self {
            total,
            chunk: u32::try_from(chunk).unwrap_or(u32::MAX),
            concurrent,
            idle,
            overall,
        })
    }
}

/// Raw-byte allowance for one part, mirroring the Host's encoded geometry:
/// base64 expansion for an encoded HTTPS result bound plus envelope/framing
/// reservations, and the logical envelope ceiling.
pub(crate) fn effective_chunk_bytes(max_chunk: u64, envelope: u64, result_max: u64) -> u64 {
    let mut allowance = max_chunk.min(u64::from(u32::MAX));
    if envelope > 0 {
        allowance =
            allowance
                .min(envelope.saturating_sub(
                    RESULT_ENVELOPE_OVERHEAD_BYTES + RESULT_FRAMING_OVERHEAD_BYTES,
                ));
    }
    if result_max > 0 {
        let raw = result_max.saturating_sub(RESULT_ENVELOPE_OVERHEAD_BYTES);
        let encoded = raw
            .saturating_mul(3)
            .saturating_div(4)
            .saturating_sub(RESULT_FRAMING_OVERHEAD_BYTES);
        allowance = allowance.min(encoded);
    }
    allowance.min(u64::from(u32::MAX))
}

fn min_positive(left: u64, right: u64) -> Option<u64> {
    match (left, right) {
        (0, 0) => None,
        (0, value) | (value, 0) => Some(value),
        (left, right) => Some(left.min(right)),
    }
}

fn duration_ms(value: Duration) -> u64 {
    u64::try_from(value.as_millis()).unwrap_or(u64::MAX)
}

fn duration_from_ms(value: u64) -> Duration {
    Duration::from_millis(value.min(24 * 60 * 60 * 1000))
}

fn payload_too_large(message: &str) -> CoreError {
    CoreError::Api {
        code: Some(ErrorCode::PayloadTooLarge),
        message: message.to_owned(),
    }
}

fn digest_mismatch(message: &str) -> CoreError {
    CoreError::Api {
        code: Some(ErrorCode::PayloadDigestMismatch),
        message: message.to_owned(),
    }
}

fn rate_limited(message: &str) -> CoreError {
    CoreError::Api {
        code: Some(ErrorCode::RateLimited),
        message: message.to_owned(),
    }
}

/// Map one relay-object read failure onto the stable Core surface.
///
/// The transport layer already turns an expired reference and a relay
/// integrity mismatch into `Expired` / `PayloadDigestMismatch`; a plain HTTP
/// status is mapped here so every relay read keeps the same contract. In
/// particular a relay 401/403 is an authorization loss, never a generic
/// `Internal`, and the legacy one-shot read keeps the Access error code instead
/// of collapsing to `Unavailable`.
fn relay_error(error: crate::access::AccessError) -> CoreError {
    match error.status {
        Some(401 | 403) => CoreError::Unauthorized,
        Some(404) => CoreError::NotFound(error.message),
        Some(429) => rate_limited(&error.message),
        _ => match error.code {
            Some(ErrorCode::Expired) => CoreError::Api {
                code: Some(ErrorCode::Expired),
                message: error.message,
            },
            Some(ErrorCode::PayloadDigestMismatch) => digest_mismatch(&error.message),
            Some(code) => CoreError::Api {
                code: Some(code),
                message: error.message,
            },
            None => error.into(),
        },
    }
}

/// Process-local concurrency and byte reservation accounting. One instance is
/// owned by a Core client and never persisted.
pub(crate) struct Downloads {
    state: Mutex<DownloadState>,
    notify: Notify,
}

#[derive(Default)]
struct DownloadState {
    active: usize,
    reserved: u64,
}

impl Downloads {
    pub(crate) fn new() -> Self {
        Self {
            state: Mutex::new(DownloadState::default()),
            notify: Notify::new(),
        }
    }

    fn active(&self) -> usize {
        self.state.lock().expect("download mutex").active
    }

    async fn acquire(
        self: &Arc<Self>,
        max_concurrent: usize,
        cancellation: &Cancellation,
    ) -> CoreResult<DownloadSlot> {
        let max_concurrent = max_concurrent.max(1);
        loop {
            {
                let mut state = self.state.lock().expect("download mutex");
                if state.active < max_concurrent {
                    state.active += 1;
                    return Ok(DownloadSlot {
                        manager: self.clone(),
                        reserved: 0,
                    });
                }
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Err(CoreError::Cancelled),
                _ = self.notify.notified() => {}
            }
        }
    }
}

struct DownloadSlot {
    manager: Arc<Downloads>,
    reserved: u64,
}

impl DownloadSlot {
    fn reserve(&mut self, bytes: u64, ceiling: u64) -> CoreResult<()> {
        if bytes == 0 {
            return Ok(());
        }
        if bytes > ceiling {
            return Err(rate_limited(
                "attachment exceeds the local transfer reservation budget",
            ));
        }
        let mut state = self.manager.state.lock().expect("download mutex");
        if state.reserved.saturating_add(bytes) > ceiling {
            return Err(rate_limited(
                "attachment download reservations are exhausted",
            ));
        }
        state.reserved += bytes;
        self.reserved = bytes;
        Ok(())
    }
}

impl Drop for DownloadSlot {
    fn drop(&mut self) {
        {
            let mut state = self.manager.state.lock().expect("download mutex");
            state.active = state.active.saturating_sub(1);
            state.reserved = state.reserved.saturating_sub(self.reserved);
        }
        self.manager.notify.notify_one();
    }
}

/// One download-owned staging file. Dropping it removes only its own bytes.
struct StagingFile {
    path: PathBuf,
    file: Option<std::fs::File>,
}

impl StagingFile {
    fn create(directory: &Path) -> CoreResult<Self> {
        for _ in 0..STAGING_ATTEMPTS {
            let path = directory.join(format!(
                ".whalerein-download-{}.part",
                crate::util::random_id(16)
            ));
            let mut options = std::fs::OpenOptions::new();
            options.write(true).create_new(true);
            #[cfg(unix)]
            {
                use std::os::unix::fs::OpenOptionsExt;
                options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
            }
            match options.open(&path) {
                Ok(file) => {
                    return Ok(Self {
                        path,
                        file: Some(file),
                    })
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => continue,
                Err(error) => return Err(save_error(&error)),
            }
        }
        Err(CoreError::Internal(
            "attachment staging file could not be created".into(),
        ))
    }

    fn write_all(&mut self, bytes: &[u8]) -> CoreResult<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| CoreError::Internal("attachment staging file is closed".into()))?;
        file.write_all(bytes).map_err(|error| save_error(&error))
    }

    fn sync_all(&mut self) -> CoreResult<()> {
        let file = self
            .file
            .as_mut()
            .ok_or_else(|| CoreError::Internal("attachment staging file is closed".into()))?;
        file.sync_all().map_err(|error| save_error(&error))
    }

    fn commit(self, target: &Path, overwrite: bool) -> CoreResult<PathBuf> {
        self.commit_with(target, overwrite, link_file, sync_directory)
    }

    /// Commit with injectable link and directory-sync operations.
    ///
    /// `link` is the no-overwrite primitive. Filesystems such as exFAT and SMB
    /// reject `hard_link`; a failed link therefore falls back to an exclusive
    /// create plus a copy that preserves no-overwrite semantics. `sync`
    /// flushes the parent directory and must not be ignored: a reported
    /// success would otherwise not be durable.
    fn commit_with<L, S>(
        mut self,
        target: &Path,
        overwrite: bool,
        link: L,
        sync: S,
    ) -> CoreResult<PathBuf>
    where
        L: FnOnce(&Path, &Path) -> std::io::Result<()>,
        S: FnOnce(&Path) -> CoreResult<()>,
    {
        self.file.take();
        if overwrite {
            replace_file(&self.path, target)?;
        } else {
            match link(&self.path, target) {
                Ok(()) => {
                    let _ = std::fs::remove_file(&self.path);
                }
                Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
                    return Err(CoreError::Conflict(
                        "destination already exists; choose another name or replace it".into(),
                    ))
                }
                Err(_) => {
                    // exFAT and SMB do not implement hard links. Copy into a
                    // freshly created target instead of overwriting an existing
                    // file; any partial target is removed on failure.
                    copy_no_overwrite(&self.path, target)?;
                    let _ = std::fs::remove_file(&self.path);
                }
            }
        }
        sync(target.parent().unwrap_or_else(|| Path::new(".")))?;
        Ok(target.to_path_buf())
    }
}

fn link_file(staging: &Path, target: &Path) -> std::io::Result<()> {
    std::fs::hard_link(staging, target)
}

/// Create `target` exclusively and copy the staging bytes into it. Never
/// replaces an existing final file and removes the partial target on failure.
fn copy_no_overwrite(staging: &Path, target: &Path) -> CoreResult<()> {
    let mut source = std::fs::File::open(staging).map_err(|error| save_error(&error))?;
    let mut options = std::fs::OpenOptions::new();
    options.write(true).create_new(true);
    #[cfg(unix)]
    {
        use std::os::unix::fs::OpenOptionsExt;
        options.mode(0o600).custom_flags(libc::O_NOFOLLOW);
    }
    let mut destination = match options.open(target) {
        Ok(file) => file,
        Err(error) if error.kind() == std::io::ErrorKind::AlreadyExists => {
            return Err(CoreError::Conflict(
                "destination already exists; choose another name or replace it".into(),
            ))
        }
        Err(error) => return Err(save_error(&error)),
    };
    let result = std::io::copy(&mut source, &mut destination).and_then(|_| destination.sync_all());
    if let Err(error) = result {
        drop(destination);
        let _ = std::fs::remove_file(target);
        return Err(save_error(&error));
    }
    Ok(())
}

impl Drop for StagingFile {
    fn drop(&mut self) {
        self.file.take();
        // The staging path is download-owned. After a successful rename it is
        // already gone; after a hard-link commit this removes the extra name.
        let _ = std::fs::remove_file(&self.path);
    }
}

#[cfg(not(windows))]
fn replace_file(staging: &Path, target: &Path) -> CoreResult<()> {
    std::fs::rename(staging, target).map_err(|error| save_error(&error))
}

#[cfg(windows)]
fn replace_file(staging: &Path, target: &Path) -> CoreResult<()> {
    if !target.exists() {
        return std::fs::rename(staging, target).map_err(|error| save_error(&error));
    }
    let backup = target.with_file_name(format!(
        ".whalerein-download-{}.replaced",
        crate::util::random_id(16)
    ));
    std::fs::rename(target, &backup).map_err(|error| save_error(&error))?;
    match std::fs::rename(staging, target) {
        Ok(()) => {
            let _ = std::fs::remove_file(&backup);
            Ok(())
        }
        Err(error) => {
            let _ = std::fs::rename(&backup, target);
            Err(save_error(&error))
        }
    }
}

fn sync_directory(directory: &Path) -> CoreResult<()> {
    #[cfg(unix)]
    {
        let file = std::fs::File::open(directory).map_err(|error| save_error(&error))?;
        file.sync_all().map_err(|error| save_error(&error))?;
    }
    #[cfg(not(unix))]
    {
        let _ = directory;
    }
    Ok(())
}

/// Map a local save failure to a bounded diagnostic code and a stable error.
/// The operating-system message may contain a path, so it is never exposed.
fn save_error(error: &std::io::Error) -> CoreError {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => {
            CoreError::Internal("attachment destination is not writable".into())
        }
        std::io::ErrorKind::StorageFull => {
            CoreError::Internal("attachment destination has no free space".into())
        }
        std::io::ErrorKind::AlreadyExists => CoreError::Conflict(
            "destination already exists; choose another name or replace it".into(),
        ),
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => {
            CoreError::InvalidInput("attachment destination does not exist".into())
        }
        _ => CoreError::Internal("attachment could not be saved locally".into()),
    }
}

#[cfg(test)]
pub(crate) fn save_error_code(error: &std::io::Error) -> &'static str {
    match error.kind() {
        std::io::ErrorKind::PermissionDenied => "permission_denied",
        std::io::ErrorKind::StorageFull => "disk_full",
        std::io::ErrorKind::AlreadyExists => "collision",
        std::io::ErrorKind::NotFound | std::io::ErrorKind::NotADirectory => "destination_missing",
        _ => "save_failed",
    }
}

fn code_for(error: &CoreError) -> &'static str {
    error.code()
}

fn validate_destination(path: &Path) -> CoreResult<()> {
    let metadata = std::fs::metadata(path).map_err(|error| {
        if error.kind() == std::io::ErrorKind::NotFound {
            CoreError::InvalidInput("attachment destination directory does not exist".into())
        } else {
            save_error(&error)
        }
    })?;
    if !metadata.is_dir() {
        return Err(CoreError::InvalidInput(
            "attachment destination must be a directory".into(),
        ));
    }
    Ok(())
}

/// Validate a Source display name or an explicit user-supplied file name.
///
/// Source suggestions may include path separators; only the last component is
/// used. Absolute paths, `..`, control characters and reserved device names
/// never become a local name. Explicit names are stricter: separators are
/// rejected rather than normalized.
/// Conventional extension for a display-safe attachment filename.
pub fn attachment_extension(media_type: &str) -> &'static str {
    match media_type {
        "image/png" => "png",
        "image/jpeg" => "jpg",
        "image/webp" => "webp",
        "image/gif" => "gif",
        "image/svg+xml" => "svg",
        "application/pdf" => "pdf",
        "text/plain" => "txt",
        _ => "bin",
    }
}

/// A stable default filename when the Source supplies no display name.
pub fn default_attachment_name(media_type: &str) -> String {
    format!("attachment.{}", attachment_extension(media_type))
}

pub(crate) fn safe_file_name(value: &str, explicit: bool) -> CoreResult<String> {
    if value.is_empty() || value.len() > MAX_SUGGESTION_BYTES {
        return Err(CoreError::InvalidInput(
            "attachment file name is invalid".into(),
        ));
    }
    if value
        .chars()
        .any(|character| character.is_control() || character == '\u{7f}')
    {
        return Err(CoreError::InvalidInput(
            "attachment file name contains control characters".into(),
        ));
    }
    if value.chars().any(is_bidi_or_zero_width) {
        return Err(CoreError::InvalidInput(
            "attachment file name contains invisible formatting characters".into(),
        ));
    }
    let normalized = value.replace('\\', "/");
    if normalized.starts_with('/')
        || normalized.split('/').any(|component| component == "..")
        || normalized
            .split_once(':')
            .is_some_and(|(drive, _)| drive.len() == 1 && drive.as_bytes()[0].is_ascii_alphabetic())
    {
        return Err(CoreError::InvalidInput(
            "attachment file name is not safe".into(),
        ));
    }
    let candidate = if explicit {
        if value.contains('/') || value.contains('\\') {
            return Err(CoreError::InvalidInput(
                "attachment file name must not contain a path".into(),
            ));
        }
        value
    } else {
        // Normalize separators: only the last component of a Source suggestion
        // can ever name a local file.
        normalized.rsplit('/').next().unwrap_or("")
    };
    if candidate.is_empty()
        || candidate == "."
        || candidate == ".."
        || candidate.starts_with('/')
        || candidate.ends_with(' ')
        || candidate.ends_with('.')
        || candidate.len() > MAX_FILENAME_BYTES
        || candidate.contains(':')
    {
        return Err(CoreError::InvalidInput(
            "attachment file name is not safe".into(),
        ));
    }
    if is_reserved_name(candidate) {
        return Err(CoreError::InvalidInput(
            "attachment file name is reserved by the operating system".into(),
        ));
    }
    Ok(candidate.to_owned())
}

/// Unicode bidirectional controls and zero-width format characters that can
/// visually reorder or hide the real extension in a file name. They have no
/// legitimate place in a downloaded attachment name.
fn is_bidi_or_zero_width(character: char) -> bool {
    matches!(
        character,
        '\u{061c}' // ARABIC LETTER MARK
            | '\u{200b}'..='\u{200f}' // ZWSP, ZWNJ, ZWJ, LRM, RLM
            | '\u{202a}'..='\u{202e}' // LRE, RLE, PDF, LRO, RLO
            | '\u{2066}'..='\u{2069}' // LRI, RLI, FSI, PDI
            | '\u{feff}' // ZERO WIDTH NO-BREAK SPACE / BOM
    )
}

fn is_reserved_name(name: &str) -> bool {
    let stem = name
        .split_once('.')
        .map(|(stem, _)| stem)
        .unwrap_or(name)
        .trim()
        .to_ascii_uppercase();
    matches!(
        stem.as_str(),
        "CON"
            | "PRN"
            | "AUX"
            | "NUL"
            | "COM1"
            | "COM2"
            | "COM3"
            | "COM4"
            | "COM5"
            | "COM6"
            | "COM7"
            | "COM8"
            | "COM9"
            | "LPT1"
            | "LPT2"
            | "LPT3"
            | "LPT4"
            | "LPT5"
            | "LPT6"
            | "LPT7"
            | "LPT8"
            | "LPT9"
    )
}

fn validate_metadata(
    metadata: &whalerein_proto::AttachmentMetadata,
    reference: &AttachmentReference,
) -> CoreResult<()> {
    let session = metadata
        .session
        .as_ref()
        .ok_or_else(|| CoreError::Security("attachment metadata is missing its session".into()))?;
    if session.host_id != reference.session.host_id
        || session.session_id != reference.session.session_id
        || metadata.attachment_ref != reference.attachment_ref
    {
        return Err(CoreError::Security(
            "attachment metadata does not match the requested scope".into(),
        ));
    }
    if metadata.media_type.is_empty() || metadata.media_type.len() > 256 {
        return Err(CoreError::Security(
            "attachment media type from the Host is invalid".into(),
        ));
    }
    if metadata.name.len() > MAX_SUGGESTION_BYTES {
        return Err(CoreError::Security(
            "attachment display name from the Host is invalid".into(),
        ));
    }
    // The relay object is the only attachment byte source. The retired
    // transfer-only metadata (a `transfer_id` with no object) is rejected so a
    // pre-object Host can never reach a download path at all.
    let object = metadata
        .object
        .as_ref()
        .ok_or_else(|| CoreError::Security("attachment object from the Host is missing".into()))?;
    if object.key.len() != 32 || !matches!(object.nonce.len(), 7 | 12) {
        return Err(CoreError::Security(
            "attachment object key material is invalid".into(),
        ));
    }
    if object.plaintext_sha256.len() != 32 {
        return Err(CoreError::Security(
            "attachment object digest is invalid".into(),
        ));
    }
    if object.object.is_none() {
        return Err(CoreError::Security(
            "attachment object reference is missing".into(),
        ));
    }
    if metadata.expires_at_unix_ms <= 0 {
        return Err(CoreError::Security(
            "attachment transfer expiry is missing".into(),
        ));
    }
    if metadata.expires_at_unix_ms <= crate::util::now_unix_ms() {
        return Err(CoreError::Api {
            code: Some(ErrorCode::Expired),
            message: "attachment transfer has expired".into(),
        });
    }
    let policy = metadata
        .policy
        .as_ref()
        .ok_or_else(|| CoreError::Security("attachment policy is missing".into()))?;
    if policy.max_chunk_bytes == 0
        || policy.max_concurrent == 0
        || policy.idle_timeout_ms == 0
        || policy.overall_timeout_ms == 0
    {
        return Err(CoreError::Security(
            "attachment policy from the Host is invalid".into(),
        ));
    }
    Ok(())
}

/// Legacy one-shot object used before the Host adopted the fragmented
/// STREAM profile. Its 12-byte nonce and whole-object AEAD remain supported so
/// existing Hosts and fixtures keep working; new objects use [`FrameReader`].
fn decrypt_attachment_object(
    reference: &str,
    size: u64,
    object: &whalerein_proto::AttachmentObject,
    ciphertext: &[u8],
) -> CoreResult<Vec<u8>> {
    if object.key.len() != 32 || object.nonce.len() != 12 {
        return Err(CoreError::Security(
            "attachment object key material is invalid".into(),
        ));
    }
    let aad = attachment_object_aad(reference, size);
    let cipher = ChaCha20Poly1305::new_from_slice(&object.key)
        .map_err(|_| CoreError::Security("attachment object key is invalid".into()))?;
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&object.nonce),
            AeadPayload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| CoreError::Security("attachment object authentication failed".into()))?;
    if plaintext.len() as u64 != size {
        return Err(digest_mismatch(
            "attachment object length does not match the declared size",
        ));
    }
    let digest = Sha256::digest(&plaintext);
    if digest.as_slice() != object.plaintext_sha256.as_slice() {
        return Err(digest_mismatch(
            "attachment object digest does not match the declared digest",
        ));
    }
    Ok(plaintext)
}

fn attachment_stream_aad(nonce: &[u8], plaintext_bytes: u64) -> Vec<u8> {
    format!(
        "whalerein/attachment/v4|{}|{plaintext_bytes}",
        hex::encode(nonce)
    )
    .into_bytes()
}

fn attachment_object_aad(reference: &str, plaintext_bytes: u64) -> Vec<u8> {
    format!("whalerein/attachment/v2|{reference}|{plaintext_bytes}").into_bytes()
}

/// STREAM AEAD tag bytes appended to every frame ciphertext.
const STREAM_FRAME_TAG_BYTES: usize = 16;
/// Host-side plaintext frame size. The last frame may be shorter or empty.
const STREAM_FRAME_PLAINTEXT_BYTES: usize = 1024 * 1024;
const STREAM_FRAME_MAX_CIPHERTEXT_BYTES: usize =
    STREAM_FRAME_PLAINTEXT_BYTES + STREAM_FRAME_TAG_BYTES;

/// What a fully consumed frame stream proved.
struct StreamedFrameSummary {
    plaintext_sha256: [u8; 32],
    plaintext_bytes: u64,
    frames: u32,
}

/// Incremental decoder for the Host's STREAM-framed attachment object.
///
/// Every frame is `u32 big-endian ciphertext_len || ciphertext`. The frame
/// whose end equals the declared ciphertext length is the final frame, which
/// lets the decoder select `decrypt_last` without buffering the object. At most
/// one partial frame (one MiB plus its tag) is retained, and each completed
/// frame is handed to the caller for immediate staging.
struct FrameReader {
    decryptor: Option<DecryptorBE32<ChaCha20Poly1305>>,
    aad: Vec<u8>,
    expected_ciphertext_bytes: u64,
    expected_plaintext_bytes: u64,
    processed_ciphertext_bytes: u64,
    pending: Vec<u8>,
    plaintext: Sha256,
    plaintext_bytes: u64,
    frames: u32,
    finished: bool,
}

impl FrameReader {
    fn new(
        key: &[u8],
        nonce: &[u8],
        aad: Vec<u8>,
        expected_ciphertext_bytes: u64,
        expected_plaintext_bytes: u64,
    ) -> CoreResult<Self> {
        let key: [u8; 32] = key
            .try_into()
            .map_err(|_| CoreError::Security("attachment object key is invalid".into()))?;
        let nonce: [u8; 7] = nonce
            .try_into()
            .map_err(|_| CoreError::Security("attachment object nonce is invalid".into()))?;
        if expected_ciphertext_bytes == 0 {
            return Err(digest_mismatch(
                "attachment object length does not match the declared size",
            ));
        }
        Ok(Self {
            decryptor: Some(DecryptorBE32::new(
                chacha20poly1305::aead::generic_array::GenericArray::from_slice(&key),
                chacha20poly1305::aead::generic_array::GenericArray::from_slice(&nonce),
            )),
            aad,
            expected_ciphertext_bytes,
            expected_plaintext_bytes,
            processed_ciphertext_bytes: 0,
            pending: Vec::new(),
            plaintext: Sha256::new(),
            plaintext_bytes: 0,
            frames: 0,
            finished: false,
        })
    }

    /// Append ciphertext bytes and emit each newly completed plaintext frame.
    ///
    /// A frame length outside the one-MiB STREAM profile, a frame that would
    /// exceed the declared ciphertext length, an authentication failure, or a
    /// byte after the final frame rejects the whole object immediately.
    fn feed<F>(&mut self, chunk: &[u8], emit: &mut F) -> CoreResult<()>
    where
        F: FnMut(&[u8]) -> CoreResult<()>,
    {
        if self.finished {
            return if chunk.is_empty() {
                Ok(())
            } else {
                Err(digest_mismatch("attachment object has trailing ciphertext"))
            };
        }
        if chunk.is_empty() {
            return Ok(());
        }
        self.pending.extend_from_slice(chunk);
        let mut consumed = 0usize;
        loop {
            let remaining = &self.pending[consumed..];
            if remaining.len() < 4 {
                break;
            }
            let frame_bytes = u32::from_be_bytes(
                remaining[..4]
                    .try_into()
                    .map_err(|_| CoreError::Security("attachment frame is invalid".into()))?,
            ) as usize;
            if !(STREAM_FRAME_TAG_BYTES..=STREAM_FRAME_MAX_CIPHERTEXT_BYTES).contains(&frame_bytes)
            {
                return Err(CoreError::Security(
                    "attachment frame length is invalid".into(),
                ));
            }
            let frame_total = 4usize + frame_bytes;
            let frame_end = self
                .processed_ciphertext_bytes
                .checked_add(frame_total as u64)
                .ok_or_else(|| {
                    digest_mismatch("attachment object length does not match the declared size")
                })?;
            if frame_end > self.expected_ciphertext_bytes {
                return Err(digest_mismatch(
                    "attachment frame exceeds the declared ciphertext",
                ));
            }
            // STREAM profile: only the frame ending at the declared ciphertext
            // may be shorter (including empty). Every earlier frame is exactly
            // one MiB of plaintext plus the 16-byte tag.
            let is_last = frame_end == self.expected_ciphertext_bytes;
            if !is_last && frame_bytes != STREAM_FRAME_MAX_CIPHERTEXT_BYTES {
                return Err(CoreError::Security(
                    "attachment non-final frame is shorter than the STREAM profile".into(),
                ));
            }
            if remaining.len() < frame_total {
                break;
            }
            let frame = &remaining[4..frame_total];
            let plaintext = if is_last {
                self.decryptor
                    .take()
                    .ok_or_else(|| CoreError::Security("attachment frame is invalid".into()))?
                    .decrypt_last(AeadPayload {
                        msg: frame,
                        aad: &self.aad,
                    })
            } else {
                self.decryptor
                    .as_mut()
                    .ok_or_else(|| CoreError::Security("attachment frame is invalid".into()))?
                    .decrypt_next(AeadPayload {
                        msg: frame,
                        aad: &self.aad,
                    })
            }
            .map_err(|_| CoreError::Security("attachment object authentication failed".into()))?;
            self.processed_ciphertext_bytes = frame_end;
            self.frames = self
                .frames
                .checked_add(1)
                .ok_or_else(|| CoreError::Security("attachment frame is invalid".into()))?;
            self.plaintext.update(&plaintext);
            self.plaintext_bytes = self
                .plaintext_bytes
                .checked_add(plaintext.len() as u64)
                .ok_or_else(|| {
                    digest_mismatch("attachment object length does not match the declared size")
                })?;
            if self.plaintext_bytes > self.expected_plaintext_bytes {
                return Err(digest_mismatch(
                    "attachment object length does not match the declared size",
                ));
            }
            self.finished = is_last;
            consumed += frame_total;
            emit(&plaintext)?;
            if self.finished {
                if consumed != self.pending.len() {
                    return Err(digest_mismatch("attachment object has trailing ciphertext"));
                }
                break;
            }
        }
        self.pending.drain(..consumed);
        Ok(())
    }

    /// Prove the stream ended exactly on a final frame and return its summary.
    fn finish(self) -> CoreResult<StreamedFrameSummary> {
        if !self.finished || self.processed_ciphertext_bytes != self.expected_ciphertext_bytes {
            return Err(digest_mismatch("attachment object ciphertext is truncated"));
        }
        if !self.pending.is_empty() {
            return Err(digest_mismatch("attachment object has trailing ciphertext"));
        }
        if self.plaintext_bytes != self.expected_plaintext_bytes {
            return Err(digest_mismatch(
                "attachment object length does not match the declared size",
            ));
        }
        Ok(StreamedFrameSummary {
            plaintext_sha256: self.plaintext.finalize().into(),
            plaintext_bytes: self.plaintext_bytes,
            frames: self.frames,
        })
    }
}

/// How one bounded relay-object read ended.
enum StreamEnd {
    Done(Result<(), RelayObjectStreamError>),
    TimedOut,
}

impl Core {
    /// Download one committed attachment to a local destination.
    ///
    /// The returned path only exists after the local file was fully verified
    /// and atomically committed. On any failure, including cancellation, all
    /// staging data owned by this download is removed and an existing final
    /// file is left untouched.
    pub async fn download_attachment<F>(
        &self,
        request: DownloadRequest,
        cancellation: &Cancellation,
        progress: F,
    ) -> CoreResult<DownloadOutcome>
    where
        F: FnMut(DownloadProgress) + Send,
    {
        self.download_attachment_with_limits(
            request,
            AttachmentLimits::default(),
            cancellation,
            progress,
        )
        .await
    }

    /// Download with explicit process-local resource limits.
    ///
    /// Operator/CLI code normally uses [`Self::download_attachment`]; this
    /// additive entry point lets a caller tighten concurrency, reservations or
    /// time budgets without changing the default request shape.
    pub async fn download_attachment_with_limits<F>(
        &self,
        request: DownloadRequest,
        limits: AttachmentLimits,
        cancellation: &Cancellation,
        mut progress: F,
    ) -> CoreResult<DownloadOutcome>
    where
        F: FnMut(DownloadProgress) + Send,
    {
        request.reference.validate()?;
        self.authorized_session(&request.reference.session)?;
        limits.validate()?;
        validate_destination(&request.destination)?;
        let explicit_name = match request.file_name.as_deref() {
            Some(name) => Some(safe_file_name(name, true)?),
            None => None,
        };
        if cancellation.is_cancelled() {
            self.attachment_diagnostic(
                "download_cancel",
                "cancelled",
                Some("cancelled"),
                0,
                None,
                None,
            );
            return Err(CoreError::Cancelled);
        }

        let mut slot = self
            .attachments
            .acquire(limits.max_concurrent, cancellation)
            .await?;
        let result = self
            .download_inner(
                &request,
                &limits,
                explicit_name,
                cancellation,
                &mut slot,
                &mut progress,
            )
            .await;
        if let Err(CoreError::Cancelled) = &result {
            self.attachment_diagnostic(
                "download_cancel",
                "cancelled",
                Some("cancelled"),
                0,
                None,
                None,
            );
        }
        result
    }

    #[allow(clippy::too_many_arguments)]
    async fn download_inner<F>(
        &self,
        request: &DownloadRequest,
        limits: &AttachmentLimits,
        explicit_name: Option<String>,
        cancellation: &Cancellation,
        slot: &mut DownloadSlot,
        progress: &mut F,
    ) -> CoreResult<DownloadOutcome>
    where
        F: FnMut(DownloadProgress) + Send,
    {
        let started = Instant::now();
        let overall_deadline = started + limits.overall_timeout;
        let idle_deadline = started + limits.idle_timeout;

        self.attachment_diagnostic("download_open", "started", None, 0, None, None);
        let open_payload = RequestPayload {
            payload: Some(request_payload::Payload::OpenAttachment(OpenAttachment {
                session: Some((&request.reference.session).into()),
                attachment_ref: request.reference.attachment_ref.clone(),
            })),
        };
        let response = match self
            .bounded_query(
                &request.reference.session.host_id,
                open_payload,
                cancellation,
                overall_deadline,
                idle_deadline,
            )
            .await
        {
            Ok(response) => response,
            Err(error) => {
                self.attachment_diagnostic(
                    "download_open",
                    "failed",
                    Some(code_for(&error)),
                    0,
                    None,
                    None,
                );
                return Err(error);
            }
        };
        let metadata = match response.payload {
            Some(response_payload::Payload::OpenAttachmentResult(OpenAttachmentResult {
                attachment: Some(metadata),
            })) => metadata,
            _ => {
                let error =
                    CoreError::Security("unexpected attachment open response payload".into());
                self.attachment_diagnostic(
                    "download_open",
                    "failed",
                    Some(code_for(&error)),
                    0,
                    None,
                    None,
                );
                return Err(error);
            }
        };
        if let Err(error) = validate_metadata(&metadata, &request.reference) {
            self.attachment_diagnostic(
                "download_open",
                "failed",
                Some(code_for(&error)),
                0,
                None,
                None,
            );
            return Err(error);
        }
        // `validate_metadata` proved the object exists. The declared size may be
        // zero only for old history rows, where the Host could not report a
        // native byte count; in that case `plaintext_bytes` is authoritative.
        let object = metadata
            .object
            .clone()
            .ok_or_else(|| CoreError::Security("attachment object is missing".into()))?;
        let effective_total = if metadata.size == 0 {
            object.plaintext_bytes
        } else {
            if object.plaintext_bytes != metadata.size {
                let error =
                    digest_mismatch("attachment object length does not match the declared size");
                self.attachment_diagnostic(
                    "download_admission",
                    "failed",
                    Some(code_for(&error)),
                    metadata.size,
                    None,
                    None,
                );
                return Err(error);
            }
            metadata.size
        };
        self.attachment_diagnostic(
            "download_open",
            "succeeded",
            None,
            effective_total,
            None,
            None,
        );

        let policy = metadata
            .policy
            .as_ref()
            .ok_or_else(|| CoreError::Security("attachment policy is missing".into()))?;
        let policy = match EffectivePolicy::resolve(policy, limits) {
            Ok(policy) => policy,
            Err(error) => {
                self.attachment_diagnostic(
                    "download_admission",
                    "failed",
                    Some(code_for(&error)),
                    effective_total,
                    None,
                    None,
                );
                return Err(error);
            }
        };
        // The Host policy bounds the whole object read. The open query above
        // had to use the local limits because the policy is only known after
        // it; a policy overall budget shorter than the elapsed open now wins.
        let policy_overall_deadline = started + policy.overall;
        if Instant::now() >= policy_overall_deadline {
            self.attachment_diagnostic(
                "download_admission",
                "failed",
                Some("timeout"),
                effective_total,
                Some(duration_ms(policy.overall)),
                None,
            );
            return Err(CoreError::Timeout);
        }
        if policy.total > 0 && effective_total > policy.total {
            let error = payload_too_large("attachment exceeds the effective total policy");
            self.attachment_diagnostic(
                "download_admission",
                "failed",
                Some(code_for(&error)),
                effective_total,
                Some(policy.total),
                None,
            );
            return Err(error);
        }
        if self.attachments.active() > policy.concurrent {
            let error = rate_limited("attachment transfer concurrency is exhausted");
            self.attachment_diagnostic(
                "download_admission",
                "failed",
                Some(code_for(&error)),
                effective_total,
                Some(policy.concurrent as u64),
                None,
            );
            return Err(error);
        }
        if let Err(error) = slot.reserve(effective_total, limits.max_reserved_bytes) {
            self.attachment_diagnostic(
                "download_admission",
                "failed",
                Some(code_for(&error)),
                effective_total,
                Some(limits.max_reserved_bytes),
                None,
            );
            return Err(error);
        }
        let suggested_name = if metadata.name.is_empty() {
            None
        } else {
            Some(metadata.name.clone())
        };
        let name = match explicit_name {
            Some(name) => name,
            None => match suggested_name.as_deref() {
                Some(name) => match safe_file_name(name, false) {
                    Ok(name) => name,
                    Err(error) => {
                        self.attachment_diagnostic(
                            "download_commit",
                            "failed",
                            Some("invalid_name"),
                            0,
                            None,
                            None,
                        );
                        return Err(error);
                    }
                },
                None => safe_file_name(&default_attachment_name(&metadata.media_type), false)?,
            },
        };
        let target = request.destination.join(&name);
        self.attachment_diagnostic(
            "download_admission",
            "succeeded",
            None,
            effective_total,
            if policy.total > 0 {
                Some(policy.total)
            } else {
                None
            },
            None,
        );

        let mut staging = match StagingFile::create(&request.destination) {
            Ok(staging) => staging,
            Err(error) => {
                self.attachment_diagnostic(
                    "download_commit",
                    "failed",
                    Some(save_code_for(&error)),
                    0,
                    None,
                    None,
                );
                return Err(error);
            }
        };
        progress(DownloadProgress {
            received: 0,
            total: effective_total,
        });

        let reference = object
            .object
            .clone()
            .ok_or_else(|| CoreError::Security("attachment object is missing".into()))?;
        let expected_sha = object.plaintext_sha256.clone();
        let client = self.access_client().await?;
        let (received, parts, digest) = if object.nonce.len() == 7 {
            let aad = attachment_stream_aad(&object.nonce, effective_total);
            let mut reader = FrameReader::new(
                &object.key,
                &object.nonce,
                aad,
                reference.ciphertext_bytes,
                effective_total,
            )?;
            let mut received = 0u64;
            let last_activity = Arc::new(Mutex::new(Instant::now()));
            // The HTTP relay has no server-side range contract, so the
            // effective chunk is applied as the per-read bound: each network
            // chunk is split before it reaches the frame decoder.
            let chunk_bound = usize::try_from(policy.chunk).unwrap_or(usize::MAX).max(1);
            let outcome = {
                let activity = last_activity.clone();
                let stream = client.stream_relay_object(&reference, |chunk| {
                    if cancellation.is_cancelled() {
                        return Err(CoreError::Cancelled);
                    }
                    for part in chunk.chunks(chunk_bound) {
                        reader.feed(part, &mut |plaintext| {
                            if plaintext.is_empty() {
                                return Ok(());
                            }
                            staging.write_all(plaintext)?;
                            received += plaintext.len() as u64;
                            // The frame reader already bounds this, but the
                            // staging offset must never exceed the declared
                            // length even if a future decoder regressed.
                            if received > effective_total {
                                return Err(digest_mismatch(
                                    "attachment content length does not match the declared size",
                                ));
                            }
                            progress(DownloadProgress {
                                received,
                                total: effective_total,
                            });
                            Ok(())
                        })?;
                    }
                    *activity.lock().expect("attachment activity mutex") = Instant::now();
                    Ok(())
                });
                tokio::pin!(stream);
                loop {
                    let now = Instant::now();
                    if now >= policy_overall_deadline {
                        break StreamEnd::TimedOut;
                    }
                    let idle_at = (*last_activity.lock().expect("attachment activity mutex")
                        + policy.idle)
                        .min(policy_overall_deadline);
                    tokio::select! {
                        _ = cancellation.cancelled() => return Err(CoreError::Cancelled),
                        _ = tokio::time::sleep_until(tokio::time::Instant::from_std(idle_at)) => {
                            let now = Instant::now();
                            if now >= policy_overall_deadline {
                                break StreamEnd::TimedOut;
                            }
                            if now.duration_since(
                                *last_activity.lock().expect("attachment activity mutex"),
                            ) >= policy.idle
                            {
                                break StreamEnd::TimedOut;
                            }
                        }
                        result = &mut stream => break StreamEnd::Done(result),
                    }
                }
            };
            match outcome {
                StreamEnd::TimedOut => {
                    // Dropping the response aborts the HTTP body read; the
                    // relay has no application-level close route to send.
                    let error = CoreError::Timeout;
                    self.attachment_diagnostic(
                        "download_verify",
                        "failed",
                        Some("timeout"),
                        received,
                        Some(duration_ms(policy.overall)),
                        None,
                    );
                    return Err(error);
                }
                StreamEnd::Done(Ok(())) => {}
                StreamEnd::Done(Err(RelayObjectStreamError::Sink(error))) => return Err(error),
                StreamEnd::Done(Err(RelayObjectStreamError::Access(error))) => {
                    return Err(relay_error(error))
                }
            }
            let summary = reader.finish()?;
            (
                summary.plaintext_bytes,
                summary.frames,
                summary.plaintext_sha256,
            )
        } else {
            let ciphertext = client
                .fetch_relay_object(&reference)
                .await
                .map_err(relay_error)?;
            let plaintext = decrypt_attachment_object(
                &request.reference.attachment_ref,
                effective_total,
                &object,
                &ciphertext,
            )?;
            staging.write_all(&plaintext)?;
            let mut hasher = Sha256::new();
            hasher.update(&plaintext);
            let received = plaintext.len() as u64;
            progress(DownloadProgress {
                received,
                total: effective_total,
            });
            (received, 1, hasher.finalize().into())
        };

        if expected_sha.len() != 32 || expected_sha != digest.as_slice() {
            let error =
                digest_mismatch("attachment content digest does not match the declared digest");
            self.attachment_diagnostic(
                "download_verify",
                "failed",
                Some(code_for(&error)),
                received,
                None,
                Some(parts),
            );
            return Err(error);
        }
        if received != effective_total {
            let error =
                digest_mismatch("attachment content length does not match the declared size");
            self.attachment_diagnostic(
                "download_verify",
                "failed",
                Some(code_for(&error)),
                received,
                None,
                Some(parts),
            );
            return Err(error);
        }
        staging.sync_all().inspect_err(|error| {
            self.attachment_diagnostic(
                "download_verify",
                "failed",
                Some(save_code_for(error)),
                received,
                None,
                Some(parts),
            );
        })?;
        self.attachment_diagnostic(
            "download_verify",
            "succeeded",
            None,
            received,
            None,
            Some(parts),
        );

        let committed = staging
            .commit(&target, request.overwrite)
            .inspect_err(|error| {
                self.attachment_diagnostic(
                    "download_commit",
                    "failed",
                    Some(save_code_for(error)),
                    received,
                    None,
                    Some(parts),
                );
            })?;
        let sha256 = hex::encode(digest);
        self.attachment_diagnostic(
            "download_commit",
            "succeeded",
            None,
            received,
            None,
            Some(parts),
        );
        progress(DownloadProgress {
            received,
            total: effective_total,
        });
        Ok(DownloadOutcome {
            path: committed,
            name,
            bytes: received,
            sha256,
            media_type: metadata.media_type,
            verified: true,
        })
    }

    async fn bounded_query(
        &self,
        host_id: &str,
        payload: RequestPayload,
        cancellation: &Cancellation,
        overall_deadline: Instant,
        idle_deadline: Instant,
    ) -> CoreResult<ResponsePayload> {
        let deadline = overall_deadline.min(idle_deadline);
        let remaining = deadline.saturating_duration_since(Instant::now());
        if remaining.is_zero() {
            return Err(CoreError::Timeout);
        }
        tokio::select! {
            _ = cancellation.cancelled() => Err(CoreError::Cancelled),
            result = tokio::time::timeout(remaining, self.query(host_id, payload)) => {
                match result {
                    Ok(result) => result,
                    Err(_) => Err(CoreError::Timeout),
                }
            }
        }
    }

    fn attachment_diagnostic(
        &self,
        stage: &'static str,
        outcome: &'static str,
        code: Option<&'static str>,
        bytes: u64,
        limit: Option<u64>,
        parts: Option<u32>,
    ) {
        self.diagnostics
            .record_stage("core", stage, outcome, code.unwrap_or("none"));
        self.diagnostics.record(DiagnosticKind::AttachmentTransfer {
            stage,
            outcome,
            code,
            bytes,
            limit,
            parts,
        });
    }
}

fn save_code_for(error: &CoreError) -> &'static str {
    match error {
        CoreError::InvalidInput(message) if message.contains("file name") => "invalid_name",
        CoreError::InvalidInput(_) => "destination_missing",
        CoreError::Conflict(_) => "collision",
        CoreError::Internal(message) if message.contains("not writable") => "permission_denied",
        CoreError::Internal(message) if message.contains("free space") => "disk_full",
        _ => "save_failed",
    }
}

#[cfg(test)]
mod tests {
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
}

#[cfg(test)]
mod download_tests {
    use super::*;
    use crate::api::test_support::{FakeAccess, FakeAttachmentObject};
    use crate::api::{ClientConfig, ClientService, Core, MemorySecretStore, PairingDecision};
    use crate::diagnostics::journal::CapturingSink;
    use std::sync::Arc;

    fn attachment(
        session: &str,
        reference: &str,
        name: &str,
        bytes: Vec<u8>,
    ) -> FakeAttachmentObject {
        FakeAttachmentObject::new(session, reference, name, bytes)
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
        let raw = include_str!("../../proto/v1/testdata/attachment_stream_v4.json");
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
                FrameReader::new(&key, &nonce, aad, ciphertext.len() as u64, plaintext_bytes)
                    .unwrap();
            let mut emitted = Vec::new();
            reader
                .feed(&ciphertext, &mut |frame| {
                    emitted.extend_from_slice(frame);
                    Ok(())
                })
                .unwrap();
            let summary = reader.finish().unwrap();
            let expected_plaintext =
                hex::decode(vector["plaintext_hex"].as_str().unwrap()).unwrap();
            assert_eq!(emitted, expected_plaintext);
            assert_eq!(summary.plaintext_bytes, plaintext_bytes);
            assert_eq!(summary.frames as usize, frames.len());
            assert_eq!(
                hex::encode(summary.plaintext_sha256),
                vector["plaintext_sha256_hex"].as_str().unwrap()
            );
        }

        // The legacy whole-object profile is still decodable, but only through
        // an actual AttachmentObject.
        let legacy = &document["legacy_v2"];
        let key = hex::decode(legacy["key_hex"].as_str().unwrap()).unwrap();
        let nonce = hex::decode(legacy["nonce_hex"].as_str().unwrap()).unwrap();
        let plaintext_bytes = legacy["plaintext_bytes"].as_u64().unwrap();
        let ciphertext = hex::decode(legacy["ciphertext_hex"].as_str().unwrap()).unwrap();
        assert_eq!(
            crate::util::sha256_hex(&ciphertext),
            legacy["ciphertext_sha256_hex"].as_str().unwrap()
        );
        let object = whalerein_proto::AttachmentObject {
            object: None,
            key,
            nonce,
            plaintext_sha256: hex::decode(legacy["plaintext_sha256_hex"].as_str().unwrap())
                .unwrap(),
            plaintext_bytes,
        };
        let plaintext = decrypt_attachment_object(
            legacy["attachment_ref"].as_str().unwrap(),
            plaintext_bytes,
            &object,
            &ciphertext,
        )
        .unwrap();
        assert_eq!(
            plaintext,
            hex::decode(legacy["plaintext_hex"].as_str().unwrap()).unwrap()
        );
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
        assert!(
            started.elapsed() < Duration::from_secs(2),
            "the Host policy deadline must abort the stream, took {:?}",
            started.elapsed()
        );
        assert!(files(&destination).is_empty());
        no_staging(&destination);
    }

    #[tokio::test]
    async fn the_legacy_one_shot_read_keeps_the_access_error_code() {
        let (directory, core, access) = paired().await;
        {
            let mut host = access.host.lock().unwrap();
            host.attachment_streaming = false;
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

    #[test]
    fn attachment_objects_decrypt_and_reject_tampering() {
        let plaintext = b"sealed attachment".to_vec();
        let key = [7u8; 32];
        let nonce = [9u8; 12];
        let reference = "handle";
        let aad = attachment_object_aad(reference, plaintext.len() as u64);
        let cipher = ChaCha20Poly1305::new((&key).into());
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                AeadPayload {
                    msg: &plaintext,
                    aad: &aad,
                },
            )
            .unwrap();
        let object = whalerein_proto::AttachmentObject {
            object: None,
            key: key.to_vec(),
            nonce: nonce.to_vec(),
            plaintext_sha256: Sha256::digest(&plaintext).to_vec(),
            plaintext_bytes: plaintext.len() as u64,
        };
        assert_eq!(
            decrypt_attachment_object(reference, plaintext.len() as u64, &object, &ciphertext)
                .unwrap(),
            plaintext
        );
        let mut tampered = ciphertext.clone();
        tampered[0] ^= 1;
        assert!(
            decrypt_attachment_object(reference, plaintext.len() as u64, &object, &tampered)
                .is_err()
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
        let mut reader =
            FrameReader::new(&key, &nonce, aad.to_vec(), frames.len() as u64, 4).unwrap();
        assert!(reader.feed(&frames, &mut |_| Ok(())).is_err());
    }
}
