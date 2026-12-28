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

#[cfg(test)]
use std::path::Path;
use std::path::PathBuf;
use std::sync::{Arc, Mutex};
use std::time::{Duration, Instant};

use chacha20poly1305::aead::{Aead, KeyInit, Payload as AeadPayload};
use chacha20poly1305::ChaCha20Poly1305;
use serde::{Deserialize, Serialize};
use sha2::{Digest, Sha256};
use tokio::sync::Notify;
use whalerein_crypto::attachment_stream::FrameDecryptor;
use whalerein_proto::{
    request_payload, response_payload, ErrorCode, IdKind, OpenAttachment, OpenAttachmentResult,
    PayloadReference, RequestPayload, ResponsePayload,
};

use crate::access::{AccessClient, RelayObjectStreamError};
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
mod staging;

#[cfg(test)]
use staging::{link_file, save_error, save_error_code};
use staging::{validate_destination, StagingFile};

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

/// Display metadata for one committed attachment occurrence.
///
/// It is read from the same scoped `OpenAttachment` query a download uses, so
/// an attachment outside the loaded history window is still describable
/// without inventing a second cache. Bytes are never fetched here. `name` is
/// the validated safe local filename a download uses: the Host's display
/// suggestion goes through the same resolution, and a missing or blank
/// suggestion uses the media-derived default.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
pub struct AttachmentDescriptor {
    pub name: String,
    pub media_type: String,
    pub size: u64,
    pub available: bool,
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
        validate_policy(policy)?;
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
            let notified = self.notify.notified();
            tokio::pin!(notified);
            notified.as_mut().enable();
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
                _ = notified => {}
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
        self.reserved = self.reserved.saturating_add(bytes);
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
        self.manager.notify.notify_waiters();
    }
}

fn code_for(error: &CoreError) -> &'static str {
    error.code()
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

/// The Source display name when it supplied one, else `None`.
///
/// Metadata reads and downloads resolve the same suggestion so a name made of
/// whitespace cannot report a default in one path and fail as unsafe in the
/// other.
fn suggested_attachment_name(metadata: &whalerein_proto::AttachmentMetadata) -> Option<&str> {
    (!metadata.name.trim().is_empty()).then_some(metadata.name.as_str())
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
    if matches!(
        stem.as_str(),
        "CON" | "PRN" | "AUX" | "NUL" | "CONIN$" | "CONOUT$"
    ) {
        return true;
    }
    // Windows reserves COM1..COM9 and LPT1..LPT9, including their
    // superscript-digit aliases (COM¹..COM³, LPT¹..LPT³).
    for prefix in ["COM", "LPT"] {
        if let Some(suffix) = stem.strip_prefix(prefix) {
            return matches!(
                suffix,
                "1" | "2" | "3" | "4" | "5" | "6" | "7" | "8" | "9" | "¹" | "²" | "³"
            );
        }
    }
    false
}

/// Resolve the safe local filename a download uses when the caller supplies no
/// explicit name.
///
/// The Host's suggestion is untrusted display input: only its final path
/// component may name a local file, and unsafe or reserved names are rejected
/// rather than saved. A missing or blank suggestion falls back to the
/// media-derived default. Metadata reads share this resolution so a descriptor
/// never advertises a different name, or reports available a name a download
/// rejects.
fn resolve_download_name(metadata: &whalerein_proto::AttachmentMetadata) -> CoreResult<String> {
    match suggested_attachment_name(metadata) {
        Some(name) => safe_file_name(name, false),
        None => safe_file_name(&default_attachment_name(&metadata.media_type), false),
    }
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
    if object.key.len() != 32
        || !matches!(
            object.nonce.len(),
            STREAM_NONCE_BYTES | LEGACY_OBJECT_NONCE_BYTES
        )
    {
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
    if metadata.size != 0 && metadata.size != object.plaintext_bytes {
        return Err(digest_mismatch(
            "attachment metadata declared size does not match the object plaintext length",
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
    validate_policy(policy)?;
    let effective_total = if metadata.size == 0 {
        object.plaintext_bytes
    } else {
        metadata.size
    };
    if policy.max_total_bytes > 0 && effective_total > policy.max_total_bytes {
        return Err(payload_too_large(
            "attachment exceeds the effective total policy",
        ));
    }
    Ok(())
}

/// Validate the Host's attachment policy shape and internal relations.
fn validate_policy(policy: &whalerein_proto::AttachmentPolicy) -> CoreResult<()> {
    if policy.max_chunk_bytes == 0
        || policy.max_concurrent == 0
        || policy.idle_timeout_ms == 0
        || policy.overall_timeout_ms == 0
    {
        return Err(CoreError::Security(
            "attachment policy from the Host is invalid".into(),
        ));
    }
    if policy.max_total_bytes > 0 && u64::from(policy.max_chunk_bytes) > policy.max_total_bytes {
        return Err(CoreError::Security(
            "attachment policy chunk exceeds its total".into(),
        ));
    }
    if policy.idle_timeout_ms >= policy.overall_timeout_ms {
        return Err(CoreError::Security(
            "attachment policy idle timeout must be below its overall timeout".into(),
        ));
    }
    Ok(())
}

fn attachment_stream_aad(nonce: &[u8], plaintext_bytes: u64) -> Vec<u8> {
    format!(
        "whalerein/attachment/v4|{}|{plaintext_bytes}",
        hex::encode(nonce)
    )
    .into_bytes()
}

fn attachment_legacy_aad(attachment_ref: &str, plaintext_bytes: u64) -> Vec<u8> {
    format!("whalerein/attachment/v2|{attachment_ref}|{plaintext_bytes}").into_bytes()
}

/// Nonce length for the current fragmented STREAM object profile.
const STREAM_NONCE_BYTES: usize = 7;
/// Nonce length for the legacy whole-object profile.
const LEGACY_OBJECT_NONCE_BYTES: usize = 12;
/// ChaCha20-Poly1305 tag bytes in the legacy whole-object profile.
const LEGACY_OBJECT_TAG_BYTES: usize = 16;

/// STREAM AEAD tag bytes appended to every frame ciphertext.
const STREAM_FRAME_TAG_BYTES: usize = 16;
/// Host-side plaintext frame size. The last frame may be shorter or empty.
const STREAM_FRAME_PLAINTEXT_BYTES: usize = whalerein_crypto::attachment_stream::FRAME_BYTES;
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
    decryptor: FrameDecryptor,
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
            decryptor: FrameDecryptor::new(&key, &nonce),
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
            let plaintext = self
                .decryptor
                .open_frame(frame, &self.aad, is_last)
                .map_err(|_| {
                    CoreError::Security("attachment object authentication failed".into())
                })?;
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

/// Decode one legacy whole-object attachment profile record.
///
/// The legacy profile uses a 12-byte nonce, one ChaCha20-Poly1305 record over
/// the whole ciphertext and the v2 AAD. It is selected only by a 12-byte nonce
/// on a required `AttachmentObject`.
fn decode_legacy_attachment_object(
    key: &[u8],
    nonce: &[u8],
    attachment_ref: &str,
    ciphertext: &[u8],
    expected_plaintext_bytes: u64,
) -> CoreResult<Vec<u8>> {
    let key: [u8; 32] = key
        .try_into()
        .map_err(|_| CoreError::Security("attachment object key is invalid".into()))?;
    let nonce: [u8; LEGACY_OBJECT_NONCE_BYTES] = nonce
        .try_into()
        .map_err(|_| CoreError::Security("attachment object nonce is invalid".into()))?;
    let expected_ciphertext_bytes = expected_plaintext_bytes
        .checked_add(LEGACY_OBJECT_TAG_BYTES as u64)
        .ok_or_else(|| {
            digest_mismatch("attachment object length does not match the declared size")
        })?;
    if (ciphertext.len() as u64) < expected_ciphertext_bytes {
        return Err(digest_mismatch("attachment object ciphertext is truncated"));
    }
    if (ciphertext.len() as u64) > expected_ciphertext_bytes {
        return Err(digest_mismatch("attachment object has trailing ciphertext"));
    }
    let aad = attachment_legacy_aad(attachment_ref, expected_plaintext_bytes);
    let cipher = ChaCha20Poly1305::new((&key).into());
    let plaintext = cipher
        .decrypt(
            (&nonce).into(),
            AeadPayload {
                msg: ciphertext,
                aad: &aad,
            },
        )
        .map_err(|_| CoreError::Security("attachment object authentication failed".into()))?;
    if plaintext.len() as u64 != expected_plaintext_bytes {
        return Err(digest_mismatch(
            "attachment object length does not match the declared size",
        ));
    }
    Ok(plaintext)
}

/// How one bounded relay-object read ended.
enum AttachmentReadOutcome {
    Finished,
    TimedOut,
}

/// Drive one relay-object read under the transfer's cancellation, idle and
/// overall deadlines. Sink and Access failures map to the same Core errors the
/// transfer surfaces; timeouts are returned for the caller's diagnostics.
async fn read_attachment_object_stream<F>(
    client: &AccessClient,
    reference: &PayloadReference,
    cancellation: &Cancellation,
    policy: &EffectivePolicy,
    overall_deadline: Instant,
    last_activity: &Arc<Mutex<Instant>>,
    mut sink: F,
) -> CoreResult<AttachmentReadOutcome>
where
    F: FnMut(&[u8]) -> CoreResult<()>,
{
    let stream = client.stream_relay_object(reference, |chunk| {
        if cancellation.is_cancelled() {
            return Err(CoreError::Cancelled);
        }
        sink(chunk)?;
        *last_activity.lock().expect("attachment activity mutex") = Instant::now();
        Ok(())
    });
    tokio::pin!(stream);
    loop {
        let now = Instant::now();
        if now >= overall_deadline {
            return Ok(AttachmentReadOutcome::TimedOut);
        }
        let idle_at = (*last_activity.lock().expect("attachment activity mutex") + policy.idle)
            .min(overall_deadline);
        tokio::select! {
            _ = cancellation.cancelled() => return Err(CoreError::Cancelled),
            _ = tokio::time::sleep_until(tokio::time::Instant::from_std(idle_at)) => {
                let now = Instant::now();
                if now >= overall_deadline {
                    return Ok(AttachmentReadOutcome::TimedOut);
                }
                if now.duration_since(
                    *last_activity
                        .lock()
                        .expect("attachment activity mutex"),
                ) >= policy.idle {
                    return Ok(AttachmentReadOutcome::TimedOut);
                }
            }
            result = &mut stream => {
                return match result {
                    Ok(()) => Ok(AttachmentReadOutcome::Finished),
                    Err(RelayObjectStreamError::Sink(error)) => Err(error),
                    Err(RelayObjectStreamError::Access(error)) => Err(relay_error(error)),
                };
            }
        }
    }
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

    /// Read verified display metadata for one attachment reference.
    ///
    /// The reference identifies a committed occurrence, not a position in the
    /// loaded page, so history paging never makes an existing attachment
    /// unresolvable. The same scope, expiry and object validation as a download
    /// applies; an unknown, foreign or expired reference is a typed error.
    pub async fn attachment_metadata(
        &self,
        reference: &AttachmentReference,
    ) -> CoreResult<AttachmentDescriptor> {
        reference.validate()?;
        self.authorized_session(&reference.session)?;
        let cancellation = Cancellation::new();
        let started = Instant::now();
        let limits = AttachmentLimits::default();
        let overall_deadline = started + limits.overall_timeout;
        let idle_deadline = started + limits.idle_timeout;
        let payload = RequestPayload {
            payload: Some(request_payload::Payload::OpenAttachment(OpenAttachment {
                session: Some((&reference.session).into()),
                attachment_ref: reference.attachment_ref.clone(),
            })),
        };
        let response = self
            .bounded_query(
                &reference.session.host_id,
                payload,
                &cancellation,
                overall_deadline,
                idle_deadline,
            )
            .await?;
        let metadata = match response.payload {
            Some(response_payload::Payload::OpenAttachmentResult(OpenAttachmentResult {
                attachment: Some(metadata),
            })) => metadata,
            // The open query expects an `OpenAttachmentResult` carrying the
            // metadata; a different variant or an omitted metadata body is a
            // peer shape mismatch, not a security decision.
            _ => return Err(CoreError::ProtocolIncompatible),
        };
        validate_metadata(&metadata, reference)?;
        let size = if metadata.size == 0 {
            metadata
                .object
                .as_ref()
                .map(|object| object.plaintext_bytes)
                .unwrap_or(0)
        } else {
            metadata.size
        };
        let name = resolve_download_name(&metadata)?;
        Ok(AttachmentDescriptor {
            name,
            media_type: metadata.media_type.clone(),
            size,
            available: true,
        })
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
                let error = CoreError::ProtocolIncompatible;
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
        let name = match explicit_name {
            Some(name) => name,
            None => match resolve_download_name(&metadata) {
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
        // The nonce length selects the object profile. A 12-byte nonce is the
        // legacy whole-object v2 compatibility profile; anything else that
        // passed validation is the current 7-byte STREAM v4 profile.
        let (received, parts, digest) = if object.nonce.len() == LEGACY_OBJECT_NONCE_BYTES {
            let expected_ciphertext_bytes = effective_total
                .checked_add(LEGACY_OBJECT_TAG_BYTES as u64)
                .ok_or_else(|| {
                    digest_mismatch("attachment object length does not match the declared size")
                })?;
            if reference.ciphertext_bytes != expected_ciphertext_bytes {
                return Err(digest_mismatch(
                    "attachment object length does not match the declared size",
                ));
            }
            let mut ciphertext = Vec::new();
            let chunk_bound = usize::try_from(policy.chunk).unwrap_or(usize::MAX).max(1);
            let last_activity = Arc::new(Mutex::new(Instant::now()));
            let outcome = read_attachment_object_stream(
                &client,
                &reference,
                cancellation,
                &policy,
                policy_overall_deadline,
                &last_activity,
                |chunk| {
                    for part in chunk.chunks(chunk_bound) {
                        ciphertext.extend_from_slice(part);
                    }
                    Ok(())
                },
            )
            .await?;
            if matches!(outcome, AttachmentReadOutcome::TimedOut) {
                let error = CoreError::Timeout;
                self.attachment_diagnostic(
                    "download_verify",
                    "failed",
                    Some("timeout"),
                    0,
                    Some(duration_ms(policy.overall)),
                    None,
                );
                return Err(error);
            }
            let plaintext = decode_legacy_attachment_object(
                &object.key,
                &object.nonce,
                &request.reference.attachment_ref,
                &ciphertext,
                effective_total,
            )?;
            staging.write_all(&plaintext)?;
            let received = plaintext.len() as u64;
            progress(DownloadProgress {
                received,
                total: effective_total,
            });
            let digest: [u8; 32] = Sha256::digest(&plaintext).into();
            (received, 1u32, digest)
        } else {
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
            let outcome = read_attachment_object_stream(
                &client,
                &reference,
                cancellation,
                &policy,
                policy_overall_deadline,
                &last_activity,
                |chunk| {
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
                    Ok(())
                },
            )
            .await?;
            if matches!(outcome, AttachmentReadOutcome::TimedOut) {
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
            let summary = reader.finish()?;
            (
                summary.plaintext_bytes,
                summary.frames,
                summary.plaintext_sha256,
            )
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
        if cancellation.is_cancelled() {
            return Err(CoreError::Cancelled);
        }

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
mod tests;

#[cfg(test)]
mod download_tests;
