//! Host request router for the relay wire.
//!
//! The router owns SIGMA-I channel state, opens encrypted query/command frames,
//! dispatches into the Hub service and seals the response. It is independent of
//! the MQTT client so the same logic is exercised by in-process tests.
//!
//! Attachment environment contract (all optional):
//!
//! * `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS`: object/cache lifetime, default 30 m.
//! * `WHALEREIN_ATTACHMENT_MIN_REMAINING_MS`: cache-hit safety margin, default
//!   5 min; a hit with less lifetime left is re-materialized.
//! * `WHALEREIN_ATTACHMENT_MAX_BYTES`: plaintext admission limit, default 16 MiB less STREAM framing.
//! * `WHALEREIN_ATTACHMENT_MAX_CHUNK_BYTES`: lower the native pull limit from its 128 KiB default.
//! * `WHALEREIN_ATTACHMENT_VERIFY_TTL_MS` / `..._NEGATIVE_TTL_MS`: verify result
//!   cache lifetimes, default 30 s / 15 s.
//! * `WHALEREIN_ATTACHMENT_VERIFY_CACHE_ENTRIES`: bounded verify cache, 4096.
//! * `WHALEREIN_HUB_ATTACHMENT_CONCURRENCY`: request/upload task limit, 8.

mod attachments;
#[cfg(feature = "test-support")]
mod fixture_replies;
mod handshake;
mod owner;
mod pairing;
mod question;
mod wait;
mod watch;

pub use owner::OwnerSnapshot;

use std::collections::HashMap;
use std::io;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, Weak};

use tokio::sync::mpsc;

use prost::Message as _;
use sha2::Digest as _;
use whalerein_crypto::{IncomingHello, Responder, HYBRID_PUBLIC_KEY_LEN};
use whalerein_proto::{
    request_payload, response_payload, validate_id, ChannelHello, ChannelReady, EncryptedFrame,
    ErrorCode, HostRequest, HostResult, IdKind, ListSessions, OnlineStatus, PairingFinish, Ping,
    Pong, RequestKind, RequestPayload, ResponsePayload, SessionList, SourceAvailability,
    SourceCatalog, SourceInstance,
};

use super::access::{AccessError, VerifyOutcome};
use super::attachment_metrics::{AttachmentMetrics, UploadFailureReason};
use super::crypto::{
    channel_prologue, request_aad, CryptoError, HostIdentity, RequestAad, SecureChannel,
};
#[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
use super::preview_trace;
use crate::observe::health::{HealthProbe, HealthServer};
use crate::observe::logging::{self, LogFields};
use crate::observe::metrics::{HubMetrics, OperationOutcome};
use crate::observe::Diagnostics;
use crate::runtime::channel::{ChannelRegistry, RegistryError};
use crate::runtime::{
    channel_counts_by_source, host_source_status, source_state, watch_counts_by_source, BuildInfo,
    CloudState, CloudStatus, ErrorLayer, RecentError, RuntimeSnapshot, SourceStatus,
};
use crate::{
    Availability, CatalogInstance, DeviceId, Hub, HubError, OperationKind, OperationPayload,
    OperationTarget, PublicApprovalId, PublicQuestionId, PublicSessionId, ReceiptState,
    RoutedOperation, ServiceMode, CURRENT_PROTOCOL_VERSION,
};

/// Relay epoch this Host implements.
pub const RELAY_VERSION: u32 = 6;

/// Deployed relay epoch. The public default is 6; a pinned regional Access
/// that has not been upgraded can be matched explicitly by the operator.
pub fn relay_version() -> u32 {
    std::env::var("WHALEREIN_HUB_RELAY_VERSION")
        .ok()
        .and_then(|value| value.parse().ok())
        .unwrap_or(RELAY_VERSION)
}
/// Last receive-advertisement generation issued by this process.
///
/// Access rejects a zero or replayed generation, and a Host reconnect must
/// never advertise a generation older than one it already published. The wall
/// clock alone can repeat within a millisecond or move backwards, so each mint
/// advances this counter atomically and is floored by the current time to stay
/// monotonic even across a clock adjustment.
static RECEIVE_GENERATION: AtomicU64 = AtomicU64::new(0);

/// Mint a fresh, strictly monotonic receive-advertisement generation.
pub(crate) fn next_receive_generation() -> u64 {
    let floor = crate::util::now_unix_ms().max(1) as u64;
    let mut current = RECEIVE_GENERATION.load(Ordering::Relaxed);
    loop {
        let next = current.saturating_add(1).max(floor);
        match RECEIVE_GENERATION.compare_exchange_weak(
            current,
            next,
            Ordering::SeqCst,
            Ordering::Relaxed,
        ) {
            Ok(_) => return next,
            Err(observed) => current = observed,
        }
    }
}

/// Application protocol carried inside the relay.
pub const APPLICATION_PROTOCOL: u32 = whalerein_proto::PROTOCOL_VERSION;
/// Routed-source contract this Host implements.
pub const ROUTING_VERSION: u32 = 1;

/// Relay link state derived from the MQTT lifecycle, never from credential or
/// route presence. A Host with a route but no CONNACK is still connecting.
const LINK_CONNECTING: u8 = 0;
const LINK_READY: u8 = 1;
const LINK_DEGRADED: u8 = 2;
const LINK_STOPPED: u8 = 3;

const MAX_PENDING_HANDSHAKES: usize = 32;
const WATCH_PROJECTION: &str = "whalerein/hub/v1";
/// Fallback download window (2 minutes) for S3 relay result objects only when
/// a request carries no deadline (`expires_at_unix_ms <= 0`). When a deadline
/// is present, Access forbids any result object from outliving it.
const RESULT_OBJECT_FALLBACK_TTL_MS: i64 = 120_000;

fn result_object_expires_at(request_expires_at_unix_ms: i64, now_unix_ms: i64) -> i64 {
    if request_expires_at_unix_ms > 0 {
        request_expires_at_unix_ms
    } else {
        now_unix_ms.saturating_add(RESULT_OBJECT_FALLBACK_TTL_MS)
    }
}

/// Sealed results above the packaged transport inline budget are uploaded and
/// referenced via S3 relay. Derived directly from the shared transport profile
/// so Core and Host never disagree on the inline threshold.
fn result_inline_limit() -> usize {
    let profile = whalerein_proto::default_transport_profile_values();
    profile
        .packet_bytes
        .saturating_sub(profile.packet_overhead_bytes) as usize
}

/// A message the transport must publish outside the request/result exchange.
pub enum Outbound {
    /// Encrypted Host event for Access to route to one device.
    Event {
        device_id: String,
        envelope: whalerein_proto::EventEnvelope,
    },
    /// Lossy preview frame; Access routes it on the device live topic.
    Live {
        device_id: String,
        envelope: whalerein_proto::EventEnvelope,
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview: Option<preview_trace::Preview>,
    },
}

#[derive(Clone)]
struct Outbox {
    sender: mpsc::Sender<Outbound>,
    overflow: Arc<tokio::sync::Notify>,
    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    preview_trace: Option<Arc<preview_trace::Queue>>,
}

impl Outbox {
    #[allow(unused_mut)] // The trace path consumes the optional preview metadata.
    fn send(&self, mut outbound: Outbound) -> Result<bool, ()> {
        let live = matches!(outbound, Outbound::Live { .. });
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        let admission = self
            .preview_trace
            .as_ref()
            .map(|trace| trace.admission(&mut outbound));
        match self.sender.try_send(outbound) {
            Ok(()) => {
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                if let Some(admission) = admission {
                    admission.accepted();
                }
                Ok(true)
            }
            Err(mpsc::error::TrySendError::Full(_)) if live => Ok(false),
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Control delivery is authoritative. Reconnect so clients
                // detect the gap and recover through their watch baseline.
                self.overflow.notify_one();
                Err(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
        }
    }
}

struct Pending {
    device: String,
    connection_ref: String,
    grant_id: String,
    device_key: [u8; HYBRID_PUBLIC_KEY_LEN],
    handshake: Responder,
    expires_at_unix_ms: i64,
}

struct PairingPending {
    device: String,
    device_public_key: Vec<u8>,
    handshake: Responder,
    display_name: String,
    platform: String,
    token_hash: String,
    expires_at_unix_ms: i64,
}

struct CompletedPairing {
    device: String,
    device_public_key: Vec<u8>,
    device_auth_hash: Vec<u8>,
    display_name: String,
    platform: String,
    token_hash: String,
    expires_at_unix_ms: i64,
}

#[derive(Clone)]
pub struct CloudRoute {
    pub service: String,
    pub environment: String,
    pub node_id: String,
    pub incarnation: String,
    pub generation: u64,
    /// Workspace the Host enrolled into. A scoped authority for another
    /// workspace must never be staged.
    pub workspace_id: String,
    /// Trusted permit issuer (the Cloud control plane origin).
    pub issuer: String,
    /// Access service origin the permit was issued for.
    pub audience: String,
}

/// One effective attachment object lifetime.
///
/// The native handle, the encrypted Access object, the metadata returned to the
/// client and the durable cache row all derive their expiry from this single
/// value. A cache hit therefore never outlives the Access object it names.
///
/// A 30-minute default gives resumable downloads plenty of room while freeing
/// S3 relay quota promptly instead of holding temporary ciphertext for half a
/// day. `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS` overrides it.
const ATTACHMENT_OBJECT_TTL_MS: i64 = 30 * 60 * 1000;
/// A cache hit with less than this much lifetime left is treated as stale: the
/// client must have enough budget to fetch the object before Access expires it.
const ATTACHMENT_MIN_REMAINING_MS: i64 = 5 * 60 * 1000;
/// Lower bound for an operator-provided object lifetime. A sub-minute TTL
/// cannot survive one upload plus one download.
const ATTACHMENT_MIN_TTL_MS: i64 = 60 * 1000;
/// Upper bound for an operator-provided object lifetime.
const ATTACHMENT_MAX_TTL_MS: i64 = 7 * 24 * 60 * 60 * 1000;
/// Default positive/negative verify result lifetimes.
const ATTACHMENT_VERIFY_POSITIVE_MS: i64 = 30_000;
const ATTACHMENT_VERIFY_NEGATIVE_MS: i64 = 15_000;
/// Bounded verify result cache size.
const ATTACHMENT_VERIFY_CACHE_ENTRIES: usize = 4096;
/// Access's default storage.max_object_bytes measures the whole ciphertext
/// object, even when S3 uploads it in multiple parts.
const DEFAULT_ACCESS_OBJECT_BYTES: u64 = 16 * 1024 * 1024;
/// Reserve length prefixes and AEAD tags for each STREAM frame, including the
/// final frame. The default fits 15 full frames and one nearly full final frame.
const ATTACHMENT_MAX_BYTES: u64 = DEFAULT_ACCESS_OBJECT_BYTES
    - (DEFAULT_ACCESS_OBJECT_BYTES / whalerein_crypto::attachment_stream::FRAME_BYTES as u64)
        * whalerein_crypto::attachment_stream::FRAME_OVERHEAD_BYTES as u64;

/// Resolve the configured attachment object lifetime.
///
/// A non-positive, non-numeric or absurd value is rejected at startup instead
/// of silently producing an object Access immediately expires.
fn parse_attachment_ttl(raw: Option<&str>) -> Result<i64, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(ATTACHMENT_OBJECT_TTL_MS);
    };
    let value = raw
        .parse::<i64>()
        .map_err(|_| format!("attachment TTL must be an integer number of milliseconds: {raw}"))?;
    if value < ATTACHMENT_MIN_TTL_MS {
        return Err(format!(
            "attachment TTL {value} ms is below the supported minimum {ATTACHMENT_MIN_TTL_MS} ms"
        ));
    }
    if value > ATTACHMENT_MAX_TTL_MS {
        return Err(format!(
            "attachment TTL {value} ms exceeds the supported maximum {ATTACHMENT_MAX_TTL_MS} ms"
        ));
    }
    Ok(value)
}

fn attachment_ttl_ms() -> i64 {
    match parse_attachment_ttl(
        std::env::var("WHALEREIN_ATTACHMENT_OBJECT_TTL_MS")
            .ok()
            .as_deref(),
    ) {
        Ok(ttl) => ttl,
        Err(error) => {
            logging::warn(
                LogFields::new("attachment", "ttl_configuration_rejected")
                    .with_error_code("attachment_ttl_invalid"),
                &format!("attachment TTL configuration rejected; using the default: {error}"),
            );
            ATTACHMENT_OBJECT_TTL_MS
        }
    }
}

/// Safety margin before expiry. Always smaller than the object lifetime.
fn attachment_min_remaining_ms(ttl_ms: i64) -> i64 {
    let configured = std::env::var("WHALEREIN_ATTACHMENT_MIN_REMAINING_MS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .unwrap_or(ATTACHMENT_MIN_REMAINING_MS);
    configured.clamp(0, ttl_ms.saturating_sub(1).max(0))
}

fn attachment_verify_positive_ms() -> i64 {
    std::env::var("WHALEREIN_ATTACHMENT_VERIFY_TTL_MS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(ATTACHMENT_VERIFY_POSITIVE_MS)
}

fn attachment_verify_negative_ms() -> i64 {
    std::env::var("WHALEREIN_ATTACHMENT_VERIFY_NEGATIVE_TTL_MS")
        .ok()
        .and_then(|value| value.trim().parse::<i64>().ok())
        .filter(|value| *value >= 0)
        .unwrap_or(ATTACHMENT_VERIFY_NEGATIVE_MS)
}

async fn attachment_disk<T: Send + 'static>(
    message: &'static str,
    operation: impl FnOnce() -> io::Result<T> + Send + 'static,
) -> Result<T, (ErrorCode, String)> {
    tokio::task::spawn_blocking(operation)
        .await
        .ok()
        .and_then(Result::ok)
        .ok_or_else(|| (ErrorCode::Internal, message.into()))
}

fn parse_attachment_max_bytes(raw: Option<&str>) -> Result<u64, String> {
    let Some(raw) = raw.map(str::trim).filter(|value| !value.is_empty()) else {
        return Ok(ATTACHMENT_MAX_BYTES);
    };
    let value = raw
        .parse::<u64>()
        .map_err(|_| format!("attachment max bytes must be an integer: {raw}"))?;
    if value == 0 {
        return Err("attachment max bytes must be positive".into());
    }
    Ok(value)
}

fn attachment_max_bytes() -> u64 {
    match parse_attachment_max_bytes(
        std::env::var("WHALEREIN_ATTACHMENT_MAX_BYTES")
            .ok()
            .as_deref(),
    ) {
        Ok(value) => value,
        Err(error) => {
            logging::warn(
                LogFields::new("attachment", "size_configuration_rejected")
                    .with_error_code("attachment_size_invalid"),
                &format!("attachment size configuration rejected; using the default: {error}"),
            );
            ATTACHMENT_MAX_BYTES
        }
    }
}

fn attachment_verify_capacity() -> usize {
    std::env::var("WHALEREIN_ATTACHMENT_VERIFY_CACHE_ENTRIES")
        .ok()
        .and_then(|value| value.trim().parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(ATTACHMENT_VERIFY_CACHE_ENTRIES)
}
/// Attachment chunks are ordinary large relay messages. Keep one chunk well
/// above the MQTT packet budget and below the envelope budget so Access stages
/// the ciphertext as a relay object instead of inline MQTT traffic.
const ATTACHMENT_CHUNK_BYTES: u64 = 8 * 1024 * 1024;
/// Native pulls stay well below the 256 KiB DSH bridge frame cap: a 128 KiB
/// chunk grows to roughly 171 KiB once base64-encoded inside the JSON frame.
const NATIVE_ATTACHMENT_CHUNK_BYTES: u32 = 128 * 1024;

fn attachment_policy(plaintext_bytes: u64) -> whalerein_proto::AttachmentPolicy {
    // Core rejects a chunk budget above the total, so the policy mirrors the
    // object it describes instead of always advertising the 8 MiB ceiling.
    let max_total_bytes = plaintext_bytes.max(1);
    whalerein_proto::AttachmentPolicy {
        max_total_bytes,
        max_chunk_bytes: max_total_bytes.min(ATTACHMENT_CHUNK_BYTES) as u32,
        max_concurrent: 4,
        idle_timeout_ms: 30_000,
        overall_timeout_ms: 300_000,
    }
}

fn attachment_open_response(metadata: whalerein_proto::AttachmentMetadata) -> ResponsePayload {
    ResponsePayload {
        payload: Some(response_payload::Payload::OpenAttachmentResult(
            whalerein_proto::OpenAttachmentResult {
                attachment: Some(metadata),
            },
        )),
        ..Default::default()
    }
}

fn claim_public_key(claim: &whalerein_proto::PairingClaim) -> Vec<u8> {
    if claim.device_public_key.len() == 32
        && claim.device_pq_public_key.len() == HYBRID_PUBLIC_KEY_LEN - 32
    {
        [
            claim.device_public_key.as_slice(),
            claim.device_pq_public_key.as_slice(),
        ]
        .concat()
    } else {
        Vec::new()
    }
}

/// Rebuild the terminal lifecycle receipt retained in a confirmed create or
/// fork journal row. The stored result already carries the public session and
/// parent identity, so recovery does not need another native call.
fn lifecycle_result_payload(row: &crate::store::JournalRow) -> Option<Vec<u8>> {
    let operation = match row.kind.as_str() {
        "create_session" => "create",
        "fork" => "fork",
        _ => return None,
    };
    let result: serde_json::Value = serde_json::from_str(row.result.as_deref()?).ok()?;
    Some(lifecycle_response(operation, &row.operation_id, &result)?.encode_to_vec())
}

fn lifecycle_response(
    operation: &str,
    operation_id: &str,
    result: &serde_json::Value,
) -> Option<ResponsePayload> {
    use whalerein_proto::LifecycleDisposition;

    let session_id = result["session_id"]
        .as_str()
        .filter(|value| !value.is_empty())?;
    let warning = result["warning"].as_str().unwrap_or_default();
    let (disposition, phase) = match warning {
        "workspace_attach_failed" => (LifecycleDisposition::ReadyWithWarning, "ATTACH"),
        _ => (LifecycleDisposition::Ready, "COMPLETE"),
    };
    Some(ResponsePayload {
        payload: Some(response_payload::Payload::LifecycleReceipt(
            whalerein_proto::LifecycleReceipt {
                session_id: session_id.into(),
                operation: operation.into(),
                disposition: disposition as i32,
                phase: phase.into(),
                warning_code: warning.into(),
                parent_session_id: result["parent_session_id"]
                    .as_str()
                    .unwrap_or_default()
                    .into(),
                operation_id: operation_id.into(),
                ..Default::default()
            },
        )),
        ..Default::default()
    })
}

fn sha256_bytes(bytes: &[u8]) -> [u8; 32] {
    let mut hasher = sha2::Sha256::new();
    hasher.update(bytes);
    hasher.finalize().into()
}

fn attachment_aad(nonce: &[u8], plaintext_bytes: u64) -> Vec<u8> {
    format!(
        "whalerein/attachment/v4|{}|{plaintext_bytes}",
        hex::encode(nonce)
    )
    .into_bytes()
}

/// Stable, bounded digest of one native attachment occurrence.
///
/// The sealed handle is deliberately excluded: a fresh history read mints a new
/// handle for the same native occurrence and must still reuse the uploaded
/// object. Every component is length-prefixed so concatenation stays
/// unambiguous, and the result is always one SHA-256 hex string.
fn attachment_identity_digest(
    host_id: &str,
    authority: &str,
    instance: &str,
    session_id: &str,
    device_id: &str,
    native: &crate::NativeAttachmentRef,
    bytes: Option<u64>,
) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"whalerein/hub/attachment-object/v4");
    for part in [
        host_id,
        authority,
        instance,
        session_id,
        // Access binds every attachment object to the reserving device and
        // answers a foreign device with 403. The Host cache must therefore be
        // device-scoped too: device B re-materializes its own object instead of
        // reusing a reference it is not allowed to read.
        device_id,
        native.attachment_id.as_str(),
        native.media_type.as_str(),
        // DSH identifies an attachment by content digest, so two uploads with
        // identical bytes can share one native id while carrying different
        // display names. The name is part of the returned metadata, not the
        // bytes, and must not be allowed to serve the first upload's name.
        native.name.as_deref().unwrap_or(""),
    ] {
        hasher.update((part.len() as u64).to_be_bytes());
        hasher.update(part.as_bytes());
    }
    if let Some(bytes) = bytes {
        hasher.update(bytes.to_be_bytes());
    }
    hex::encode(hasher.finalize())
}

/// Cache identity for one encrypted attachment object. Native bytes are
/// authoritative; the opened size is only the fallback for history entries
/// that predate byte metadata.
fn attachment_cache_key(
    host_id: &str,
    authority: &str,
    instance: &str,
    session_id: &str,
    device_id: &str,
    native: &crate::NativeAttachmentRef,
    size: u64,
) -> String {
    attachment_identity_digest(
        host_id,
        authority,
        instance,
        session_id,
        device_id,
        native,
        Some(native.bytes.unwrap_or(size)),
    )
}

/// Single-flight identity for one native attachment occurrence. Size is not
/// part of the key so concurrent opens of the same attachment share one native
/// read and one upload even when only some handles carry byte metadata.
///
/// The flight is device-scoped for the same reason as the cache key: one
/// Access object belongs to exactly one device.
fn attachment_flight_key(
    host_id: &str,
    authority: &str,
    instance: &str,
    session_id: &str,
    device_id: &str,
    native: &crate::NativeAttachmentRef,
) -> String {
    attachment_identity_digest(
        host_id, authority, instance, session_id, device_id, native, None,
    )
}

/// One in-flight materialization of an attachment object. Waiters observe the
/// same `Ok` or `Err` result; the entry is removed once the flight settles so a
/// failed flight is never cached.
type AttachmentFlight =
    tokio::sync::OnceCell<Result<whalerein_proto::AttachmentMetadata, (ErrorCode, String)>>;

/// Owns one opened native attachment handle until it is closed exactly once.
///
/// Every fallible step after `attachment_open` may return early. The guard
/// closes the native handle on the success path, and its `Drop` spawns the same
/// close if the materialization future is cancelled or panics, so a failed
/// pull, spool or upload never leaks a native reader or an `open=1` row.
struct OpenAttachmentGuard {
    hub: Arc<Hub>,
    device: DeviceId,
    handle: Option<String>,
}

impl OpenAttachmentGuard {
    fn new(hub: Arc<Hub>, device: &DeviceId, handle: &str) -> Self {
        Self {
            hub,
            device: device.clone(),
            handle: Some(handle.to_string()),
        }
    }

    async fn close(&mut self, cancel: bool) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let _ = self
            .hub
            .attachment_close(&self.device, &handle, cancel)
            .await;
    }
}

impl Drop for OpenAttachmentGuard {
    fn drop(&mut self) {
        let Some(handle) = self.handle.take() else {
            return;
        };
        let hub = Arc::clone(&self.hub);
        let device = self.device.clone();
        if let Ok(runtime) = tokio::runtime::Handle::try_current() {
            runtime.spawn(async move {
                let _ = hub.attachment_close(&device, &handle, true).await;
            });
        }
    }
}

/// One startup and periodic attachment maintenance pass.
async fn attachment_maintenance_once(
    hub: &Hub,
    now: i64,
    metrics: &AttachmentMetrics,
    clean_spool: bool,
) {
    let Some(binding) = hub.authority() else {
        return;
    };
    let authority = binding.authority.as_str();
    if let Ok(purged) = hub.store().purge_expired_attachment_objects(now) {
        if purged > 0 {
            metrics.ttl_evictions(purged as u64);
            logging::info(
                LogFields::new("attachment", "cache_purge"),
                &format!("attachment cache purge removed={purged}"),
            );
        }
    }
    let cutoff = now.saturating_sub(attachment_ttl_ms());
    // Crash-left spool files are older than the object TTL by definition; a
    // live spool is always younger than one upload. An injected test clock
    // skips this scan so it cannot touch another test's live spool.
    if clean_spool {
        let spool_dir = attachment_spool_directory(hub);
        crate::transport::attachment_spool::cleanup_stale_spool_files(&spool_dir, cutoff);
    }
    if let Ok(handles) = hub.store().stale_open_attachments(authority, cutoff) {
        for handle in handles {
            if hub
                .reap_attachment(&binding.authority, &handle)
                .await
                .is_ok()
            {
                logging::warn(
                    LogFields::new("attachment", "leaked_handle_reaped"),
                    "the attachment reaper closed one leaked native handle",
                );
            }
        }
    }
}

/// Delete Access objects and local rows without needing a live router.
///
/// Shared by the router cleanup methods and the revocation handler so the
/// latter never constructs a second router (which would also start a second
/// metrics listener).
async fn purge_attachment_rows_with(
    hub: &Hub,
    authority: &crate::types::AuthorityId,
    access: Option<&crate::transport::access::AccessClient>,
    identity: &HostIdentity,
    host_id: &str,
    rows: &[crate::store::AttachmentObjectRow],
    verify_cache: &crate::transport::attachment_verify_cache::AttachmentVerifyCache,
) -> usize {
    let mut removed = 0;
    for row in rows {
        if !row.object_id.is_empty() {
            verify_cache.invalidate(&row.object_id);
            if let Some(access) = access {
                if let Err(error) = access
                    .delete_attachment_object(&row.object_id, host_id, &row.device_id, "", identity)
                    .await
                {
                    logging::warn(
                        LogFields::new("attachment", "cleanup_delete_failed")
                            .with_error_code("attachment_object_delete_failed"),
                        &format!(
                            "attachment cleanup delete failed object={} class={}",
                            row.object_id.chars().take(16).collect::<String>(),
                            HostRouter::access_error_label(&error)
                        ),
                    );
                }
            }
        }
        if hub
            .store()
            .delete_attachment_object_versioned(authority.as_str(), &row.cache_key, &row.object_id)
            .unwrap_or(false)
        {
            removed += 1;
        }
    }
    removed
}

async fn purge_device_attachments_with(
    hub: &Hub,
    authority: &crate::types::AuthorityId,
    access: Option<&crate::transport::access::AccessClient>,
    identity: &HostIdentity,
    host_id: &str,
    device_id: &str,
    verify_cache: &crate::transport::attachment_verify_cache::AttachmentVerifyCache,
) -> usize {
    let rows = hub
        .store()
        .attachment_objects_for_device(authority.as_str(), device_id)
        .unwrap_or_default();
    // Device revocation only releases the revoked device's own rows and
    // Access objects. Access already enforces object ownership per device and
    // commits a grant revocation before it disconnects the device and notifies
    // this Host (docs/architecture.md, "Security and recovery"), so by the time
    // this cleanup runs the revoked device can no longer read its object from
    // Access either. Fencing the shared conversation scope here would add no
    // protection for that device while invalidating every other device's
    // cached objects in the same conversation.
    purge_attachment_rows_with(
        hub,
        authority,
        access,
        identity,
        host_id,
        &rows,
        verify_cache,
    )
    .await
}

async fn run_attachment_maintenance(hub: std::sync::Weak<Hub>, metrics: Arc<AttachmentMetrics>) {
    let interval = std::time::Duration::from_secs(60 * 60);
    loop {
        let Some(hub) = hub.upgrade() else {
            return;
        };
        attachment_maintenance_once(&hub, crate::util::now_unix_ms(), &metrics, true).await;
        drop(hub);
        tokio::time::sleep(interval).await;
    }
}

/// Result of one durable cache row lookup before remote verification.
enum AttachmentCacheLookup {
    Hit(Box<whalerein_proto::AttachmentMetadata>),
    Dead {
        object_id: Option<String>,
        reason: &'static str,
    },
    Miss,
}

/// Stable per-Host spool directory under the process temporary directory.
///
/// The name is derived from the state directory, so two Hosts sharing /tmp
/// never reap each other's live uploads. `TMPDIR` still selects the filesystem.
fn attachment_spool_directory(hub: &Hub) -> std::path::PathBuf {
    let digest = sha2::Sha256::digest(hub.config().state_dir.as_os_str().as_encoded_bytes());
    std::env::temp_dir().join(format!(
        "whalerein-attachment-spool-{}",
        hex::encode(&digest[..8])
    ))
}

pub struct HostRouter {
    hub: Arc<Hub>,
    host_id: String,
    identity: HostIdentity,
    pending: Mutex<HashMap<String, Pending>>,
    pairing_pending: Mutex<HashMap<String, PairingPending>>,
    completed_pairings: Mutex<HashMap<String, CompletedPairing>>,
    channel_registry: Arc<ChannelRegistry>,
    waits: wait::ScopedWaits,
    #[cfg(feature = "test-support")]
    fixture_wait_limit_ms: AtomicU64,
    #[cfg(feature = "test-support")]
    fixture_answer_limit_ms: AtomicU64,
    #[cfg(feature = "test-support")]
    fixture_reply_drop: Mutex<fixture_replies::ReplyDrop>,
    #[cfg(feature = "test-support")]
    fixture_watch_drops: Arc<watch::FixtureWatchDrops>,
    channel_authority: Mutex<Option<crate::AuthorityId>>,
    /// Process diagnostics ring, installed by the app runtime. Optional so an
    /// embedded router can run without observation.
    diagnostics: Mutex<Option<Arc<Diagnostics>>>,
    /// Process metrics, installed by the app runtime. Kept separate from the
    /// attachment-only [`AttachmentMetrics`] so both surfaces stay explicit.
    hub_metrics: Mutex<Option<Arc<HubMetrics>>>,
    authority_public_key: Mutex<Option<[u8; 32]>>,
    session_authorities: Arc<Mutex<HashMap<String, whalerein_proto::ScopedAuthority>>>,
    cloud_route: Mutex<Option<CloudRoute>>,
    route_challenge: String,
    outbox: Mutex<Option<Outbox>>,
    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    preview_trace: std::sync::OnceLock<Arc<preview_trace::Capture>>,
    access: Arc<Mutex<Option<crate::transport::access::AccessClient>>>,
    attachment_flights: Mutex<HashMap<String, Arc<AttachmentFlight>>>,
    spool_dir: std::path::PathBuf,
    attachment_ttl_ms: i64,
    attachment_min_remaining_ms: i64,
    attachment_max_bytes: AtomicU64,
    attachment_native_chunk_bytes: u32,
    verify_cache: Arc<crate::transport::attachment_verify_cache::AttachmentVerifyCache>,
    metrics: Arc<AttachmentMetrics>,
    maintenance_started: AtomicBool,
    /// Set on every broker connect and cleared only by the final authoritative
    /// revocation replay. Handshake, pairing and watch are fenced meanwhile.
    revocations_pending: AtomicBool,
    /// Serializes revocation notice application and decides whether the final
    /// replay may open the gate. Notices that arrived earlier but are still
    /// applying keep it closed.
    revocation_gate: RevocationGate,
    /// MQTT link lifecycle. Only a CONNACK can move this to ready.
    relay_link: AtomicU8,
    /// QoS 1 publishes the broker rejected with PUBACK/PUBREC `0x97` (quota
    /// exceeded). They are counted, never treated as a credential failure.
    quota_rejected_publishes: AtomicU64,
    #[cfg(test)]
    spool_fail_next: AtomicBool,
}

/// Readiness and snapshot probe for an embedded relay's localhost listener.
///
/// It holds only a weak router reference so the observability task never keeps
/// the Hub's single-writer state lock alive after the relay shuts down.
struct RouterHealthProbe {
    router: Weak<HostRouter>,
}

impl RouterHealthProbe {
    fn with_router<T>(&self, project: impl FnOnce(&HostRouter) -> T) -> Option<T> {
        self.router.upgrade().map(|router| project(&router))
    }
}

impl HealthProbe for RouterHealthProbe {
    fn store_writable(&self) -> bool {
        self.with_router(|router| !router.hub.is_closed())
            .unwrap_or(false)
    }

    fn cloud_ready(&self) -> bool {
        self.with_router(|router| router.cloud_status().state == CloudState::Ready)
            .unwrap_or(false)
    }

    fn standalone_ready(&self) -> bool {
        self.with_router(|router| router.hub.service_status().mode == Some(ServiceMode::Standalone))
            .unwrap_or(false)
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        self.with_router(HostRouter::observability_snapshot)
            .unwrap_or_default()
    }
}

/// Per-broker-connection revocation replay state.
///
/// A broker connect starts a new epoch. Every notice registers in flight before
/// it waits for the apply lock, so a final notice that wins the lock while an
/// earlier notice is still queued cannot open the gate. The gate opens only
/// when the last in-flight notice leaves, the final notice succeeded, and no
/// persistence/revoke work in the batch failed.
#[derive(Default)]
struct RevocationGate {
    epoch: AtomicU64,
    in_flight: AtomicUsize,
    batch: Mutex<RevocationBatch>,
}

#[derive(Default)]
struct RevocationBatch {
    epoch: u64,
    final_applied: bool,
    failed: bool,
}

impl RevocationGate {
    /// Start a new authoritative replay epoch, discarding the previous
    /// batch's verdict. Notices from the previous epoch keep running but can
    /// no longer open the gate.
    fn reset(&self) {
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        let mut batch = self.lock();
        batch.epoch = epoch;
        batch.final_applied = false;
        batch.failed = false;
    }

    /// Register one notice as in flight before it waits for the apply lock.
    fn enter(&self) -> u64 {
        self.in_flight.fetch_add(1, Ordering::SeqCst);
        self.epoch.load(Ordering::SeqCst)
    }

    fn lock(&self) -> MutexGuard<'_, RevocationBatch> {
        self.batch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Record the outcome of one applied notice while the apply lock is held.
    fn record(
        &self,
        batch: &mut RevocationBatch,
        ticket_epoch: u64,
        final_notice: bool,
        succeeded: bool,
    ) {
        if batch.epoch != ticket_epoch {
            return;
        }
        if !succeeded {
            batch.failed = true;
        }
        if final_notice && succeeded {
            batch.final_applied = true;
        }
    }

    /// End one notice's in-flight registration. `true` means this was the last
    /// in-flight notice and the completed batch is safe to open.
    fn leave(&self) -> bool {
        let remaining = self
            .in_flight
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining != 0 {
            return false;
        }
        let batch = self.lock();
        batch.epoch == self.epoch.load(Ordering::SeqCst) && batch.final_applied && !batch.failed
    }
}

impl HostRouter {
    pub fn new(hub: Arc<Hub>, host_id: impl Into<String>, identity: HostIdentity) -> Self {
        let attachment_ttl_ms = attachment_ttl_ms();
        if attachment_ttl_ms > 24 * 60 * 60 * 1000 {
            logging::warn(
                LogFields::new("attachment", "ttl_exceeds_access_retention")
                    .with_error_code("attachment_ttl_too_long"),
                &format!(
                    "attachment TTL {attachment_ttl_ms} ms exceeds the default Access retention; verify storage.retention is raised before serving"
                ),
            );
        }
        let metrics = Arc::new(AttachmentMetrics::default());
        // Spool files live in a per-state-directory subdirectory of the Host
        // temporary directory. TMPDIR still controls the disk used for spooling
        // (so an ENOSPC drill is meaningful), while the state-dir-derived name
        // gives startup an exact set of crash leftovers to reap.
        let spool_dir = attachment_spool_directory(&hub);
        if let Err(error) = std::fs::create_dir_all(&spool_dir) {
            logging::warn(
                LogFields::new("attachment", "spool_directory_failed")
                    .with_error_code("attachment_spool_unavailable"),
                &format!("attachment spool directory could not be created: {error}"),
            );
        }
        #[cfg(unix)]
        {
            use std::os::unix::fs::PermissionsExt as _;
            let _ = std::fs::set_permissions(&spool_dir, std::fs::Permissions::from_mode(0o700));
        }
        let removed = crate::transport::attachment_spool::cleanup_spool_directory(&spool_dir);
        if removed > 0 {
            logging::info(
                LogFields::new("attachment", "spool_recovered"),
                &format!("attachment spool recovered files={removed}"),
            );
        }
        let channel_authority = hub.authority().map(|binding| binding.authority);
        let router = Self {
            hub,
            host_id: host_id.into(),
            identity,
            pending: Mutex::new(HashMap::new()),
            pairing_pending: Mutex::new(HashMap::new()),
            completed_pairings: Mutex::new(HashMap::new()),
            channel_registry: Arc::new(ChannelRegistry::new()),
            waits: wait::ScopedWaits::default(),
            #[cfg(feature = "test-support")]
            fixture_wait_limit_ms: AtomicU64::new(u64::MAX),
            #[cfg(feature = "test-support")]
            fixture_answer_limit_ms: AtomicU64::new(30_000),
            #[cfg(feature = "test-support")]
            fixture_reply_drop: Mutex::default(),
            #[cfg(feature = "test-support")]
            fixture_watch_drops: Arc::default(),
            channel_authority: Mutex::new(channel_authority),
            diagnostics: Mutex::new(None),
            hub_metrics: Mutex::new(None),
            authority_public_key: Mutex::new(None),
            session_authorities: Arc::new(Mutex::new(HashMap::new())),
            cloud_route: Mutex::new(None),
            route_challenge: crate::util::random_hex(16),
            outbox: Mutex::new(None),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview_trace: std::sync::OnceLock::new(),
            access: Arc::new(Mutex::new(None)),
            attachment_flights: Mutex::new(HashMap::new()),
            spool_dir,
            attachment_ttl_ms,
            attachment_min_remaining_ms: attachment_min_remaining_ms(attachment_ttl_ms),
            attachment_max_bytes: AtomicU64::new(attachment_max_bytes()),
            attachment_native_chunk_bytes: std::env::var("WHALEREIN_ATTACHMENT_MAX_CHUNK_BYTES")
                .ok()
                .and_then(|value| value.trim().parse::<u32>().ok())
                .filter(|value| *value > 0)
                .map_or(NATIVE_ATTACHMENT_CHUNK_BYTES, |value| {
                    value.min(NATIVE_ATTACHMENT_CHUNK_BYTES)
                }),
            verify_cache: Arc::new(
                crate::transport::attachment_verify_cache::AttachmentVerifyCache::new(
                    attachment_verify_positive_ms(),
                    attachment_verify_negative_ms(),
                    attachment_verify_capacity(),
                ),
            ),
            metrics,
            maintenance_started: AtomicBool::new(false),
            revocations_pending: AtomicBool::new(false),
            revocation_gate: RevocationGate::default(),
            relay_link: AtomicU8::new(LINK_CONNECTING),
            quota_rejected_publishes: AtomicU64::new(0),
            #[cfg(test)]
            spool_fail_next: AtomicBool::new(false),
        };
        router.ensure_maintenance();
        router
    }

    /// Attachment counters owned by this router, rendered by the unified
    /// `/metrics` surface.
    pub fn attachment_metrics(&self) -> Arc<AttachmentMetrics> {
        Arc::clone(&self.metrics)
    }

    /// Start the loopback observability listener for an embedded relay host.
    ///
    /// Returns `None` when `WHALEREIN_HUB_METRICS_ADDR` is unset; an embedded
    /// relay must not open a listener the operator did not ask for. When set,
    /// the address is validated as loopback and the listener serves the unified
    /// [`HubMetrics`] — including this router's attachment counters — on the
    /// same `/metrics`, `/healthz`, `/readyz` and `/debug/state` surface as the
    /// app runtime.
    ///
    /// The app runtime composes its own listener from its richer probe, so it
    /// must not call this a second time: that would bind the configured port
    /// twice.
    pub async fn start_metrics_server(
        self: &Arc<Self>,
        metrics: Arc<HubMetrics>,
    ) -> io::Result<Option<HealthServer>> {
        metrics.set_attachment_metrics(self.attachment_metrics());
        self.set_hub_metrics(Arc::clone(&metrics));
        let probe: Arc<dyn HealthProbe> = Arc::new(RouterHealthProbe {
            router: Arc::downgrade(self),
        });
        HealthServer::start_if_configured(probe, metrics).await
    }

    /// Test seam for metrics produced by one router.
    #[cfg(test)]
    pub(crate) fn metrics_snapshot(&self) -> String {
        self.metrics.render()
    }

    /// Display-safe snapshot of the live channel and watch state owned by the
    /// runtime. The snapshot carries opaque Host-local ids only.
    pub fn channel_summaries(
        &self,
    ) -> (
        Vec<crate::runtime::ChannelSummary>,
        Vec<crate::runtime::WatchSummary>,
    ) {
        self.channel_registry.summaries()
    }

    /// Install the process diagnostics ring owned by the app runtime.
    ///
    /// The same ring backs `/debug/state`, the Host snapshot and doctor, so a
    /// router-recorded transport or channel error is visible on every surface.
    pub fn set_diagnostics(&self, diagnostics: Arc<Diagnostics>) {
        *self
            .diagnostics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(diagnostics);
    }

    /// Install the process metrics owned by the app runtime.
    ///
    /// The router reads cloud reconnects and the last ready timestamp from this
    /// handle instead of synthesising them at snapshot time.
    pub fn set_hub_metrics(&self, metrics: Arc<HubMetrics>) {
        *self
            .hub_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(metrics);
    }

    fn diagnostics(&self) -> Option<Arc<Diagnostics>> {
        self.diagnostics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    fn hub_metrics(&self) -> Option<Arc<HubMetrics>> {
        self.hub_metrics
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Whether an authoritative revocation replay is still outstanding.
    fn revocations_pending(&self) -> bool {
        self.revocations_pending.load(Ordering::SeqCst)
    }

    fn set_revocations_pending(&self, pending: bool) {
        self.revocations_pending.store(pending, Ordering::SeqCst);
    }

    /// Fence new channels until Access replays its authoritative revocations.
    /// Called on every broker connect, before the request subscription can
    /// deliver a handshake.
    pub(crate) fn note_broker_connected(&self) {
        self.revocation_gate.reset();
        self.set_revocations_pending(true);
    }

    /// The MQTT transport observed a CONNACK. Only this transition may mark
    /// Cloud ready and record the ready timestamp.
    pub fn note_cloud_ready(&self) {
        self.relay_link.store(LINK_READY, Ordering::SeqCst);
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Ready);
            metrics.mark_cloud_ready(crate::util::now_unix_ms());
        }
    }

    /// The broker connection was lost after a successful CONNACK. A failure
    /// before the first CONNACK stays `connecting`; there is nothing degraded
    /// yet, and readiness must not flip either way from a failed attempt.
    pub(crate) fn note_cloud_lost(&self) {
        let previous = self.relay_link.load(Ordering::SeqCst);
        if previous != LINK_READY {
            return;
        }
        self.relay_link.store(LINK_DEGRADED, Ordering::SeqCst);
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Degraded);
        }
    }

    /// Count one QoS 1 publish the broker rejected for quota (`0x97`). Returns
    /// the new total. This is an expected cost-control outcome, so the link
    /// stays ready and no credential is cleared.
    pub(crate) fn record_quota_rejected_publish(&self) -> u64 {
        self.quota_rejected_publishes
            .fetch_add(1, Ordering::Relaxed)
            + 1
    }

    /// Total QoS 1 publishes rejected for quota since this router started.
    #[cfg(test)]
    pub(crate) fn quota_rejected_publishes(&self) -> u64 {
        self.quota_rejected_publishes.load(Ordering::Relaxed)
    }

    pub(super) fn requires_cloud_credentials(&self) -> bool {
        self.cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    /// The MQTT transport loop ended. Readiness reports `stopped` instead of a
    /// stale `ready` or an invented `connecting`.
    pub fn note_transport_stopped(&self) {
        self.fence_connection();
        self.relay_link.store(LINK_STOPPED, Ordering::SeqCst);
        if let Some(metrics) = self.hub_metrics() {
            metrics.set_cloud_state(CloudState::Stopped);
        }
    }

    /// Whether a durable revocation still fences the caller's grant generation.
    ///
    /// Access stamps the active grant generation on every forwarded request and
    /// the newly committed generation on a pairing COMMIT. A revocation only
    /// denies a grant at or below its recorded generation, so a newer grant
    /// created by re-pairing supersedes an older fence. A store failure keeps
    /// the gate closed.
    fn device_revoked(&self, device: &DeviceId, grant_generation: u64) -> bool {
        let Some(binding) = self.hub.authority() else {
            return false;
        };
        let generation = i64::try_from(grant_generation).unwrap_or(i64::MAX);
        match self
            .hub
            .store()
            .revocation_generation(binding.authority.as_str(), device.as_str())
        {
            Ok(Some(revoked)) => revoked >= generation,
            Ok(None) => false,
            Err(_) => true,
        }
    }

    /// Persist the grant generation this Host just installed for a Device.
    ///
    /// A revocation notice only revokes the generation it names, so the
    /// installed generation is the durable comparison point that keeps a
    /// delayed replay of an older notice from tearing down a repaired grant.
    fn persist_installed_generation(&self, device: &str, grant_generation: u64) -> bool {
        let Some(binding) = self.hub.authority() else {
            return true;
        };
        let generation = i64::try_from(grant_generation).unwrap_or(i64::MAX);
        match self.hub.store().record_installed_generation(
            binding.authority.as_str(),
            device,
            generation,
            crate::util::now_unix_ms(),
        ) {
            Ok(()) => true,
            Err(_) => {
                self.record_diagnostic(
                    "grant_generation_persist_failed",
                    ErrorLayer::Router,
                    "installed grant generation could not be persisted",
                );
                false
            }
        }
    }

    /// Count each superseded watch baseline once.
    fn record_watch_replacements(&self, replacements: usize) {
        let Some(metrics) = self.hub_metrics() else {
            return;
        };
        for _ in 0..replacements {
            metrics.record_watch_replacement();
        }
    }

    /// Recent diagnostic errors from the installed ring, newest first.
    ///
    /// An embedded router without an installed ring reports no errors; it never
    /// fabricates an empty success.
    pub fn recent_errors(&self) -> Vec<RecentError> {
        self.diagnostics()
            .map(|diagnostics| diagnostics.recent())
            .unwrap_or_default()
    }

    /// Record one display-safe diagnostic and count it once.
    ///
    /// Callers pass a stable code and a redacted summary. The summary is
    /// redacted again by [`Diagnostics`].
    pub fn record_diagnostic(
        &self,
        code: impl Into<String>,
        layer: ErrorLayer,
        message: impl Into<String>,
    ) {
        let Some(diagnostics) = self.diagnostics() else {
            return;
        };
        diagnostics.record_error(code, layer, None::<String>, message);
        if let Some(metrics) = self.hub_metrics() {
            metrics.record_error();
            metrics.set_recent_errors(diagnostics.len() as u64);
        }
    }

    /// Record one transport-layer diagnostic.
    pub fn record_transport_error(&self, code: impl Into<String>, message: impl Into<String>) {
        self.record_diagnostic(code, ErrorLayer::Transport, message);
    }

    /// Count one completed operation exactly once.
    fn record_operation_outcome(&self, kind: &OperationKind, outcome: OperationOutcome) {
        if let Some(metrics) = self.hub_metrics() {
            metrics.record_operation(kind, outcome);
        }
    }

    /// Display-safe Cloud status derived from the service selection, the
    /// installed route and the process metrics.
    pub fn cloud_status(&self) -> CloudStatus {
        let service = self.hub.service_status();
        let link = self.relay_link.load(Ordering::SeqCst);
        let state = match service.mode {
            None | Some(ServiceMode::Standalone) => CloudState::Disabled,
            Some(ServiceMode::Cloud) => match link {
                LINK_READY => CloudState::Ready,
                LINK_DEGRADED => CloudState::Degraded,
                LINK_STOPPED => CloudState::Stopped,
                _ => CloudState::Connecting,
            },
        };
        let (reconnects, last_ready_unix_ms) = self
            .hub_metrics()
            .map(|metrics| {
                (
                    metrics.cloud_reconnects(),
                    metrics.cloud_last_ready_unix_ms(),
                )
            })
            .unwrap_or((0, None));
        let last_error = if service.mode == Some(ServiceMode::Cloud) {
            self.recent_errors().into_iter().find(|error| {
                // The relay reports its failures on the Transport layer while
                // Cloud-specific failures use Cloud. The owner-facing Cloud
                // notice must show either, never an empty slot because only one
                // layer was accepted. `recent()` is newest-first and the
                // records are already redacted by the diagnostics ring.
                matches!(error.layer, ErrorLayer::Cloud | ErrorLayer::Transport)
            })
        } else {
            // A Standalone Hub has no Cloud status to explain; its transport
            // errors stay in the recent-errors list.
            None
        };
        CloudStatus {
            state,
            authority: None,
            reconnects,
            last_ready_unix_ms,
            last_error,
        }
    }

    /// Build the canonical, display-safe runtime snapshot for diagnostics.
    ///
    /// Sources come from the checked catalog for this authenticated device,
    /// channels and watches from the runtime registry, Cloud counters from the
    /// installed metrics, and recent errors from the installed diagnostics ring.
    /// Nothing here probes a directory or a source again. The catalog check runs
    /// first, so a device without read rights receives the typed denial instead
    /// of channel or Cloud facts.
    fn runtime_snapshot(&self, device: &DeviceId) -> Result<RuntimeSnapshot, (ErrorCode, String)> {
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        let now = crate::util::now_unix_ms();
        let cloud = self.cloud_status();
        Ok(self
            .project_snapshot(catalog.instances, cloud, now)
            .with_anonymous_channels())
    }

    /// Snapshot for the embedded relay's loopback `/metrics` listener.
    ///
    /// The embedded Host has no device-scoped request to authenticate, so it
    /// projects the local owner catalog instead. Failures leave the source
    /// gauges empty rather than failing the scrape; attachment and transport
    /// counters stay available regardless.
    fn observability_snapshot(&self) -> RuntimeSnapshot {
        let now = crate::util::now_unix_ms();
        let cloud = self.cloud_status();
        let instances = self.hub.owner_catalog().unwrap_or_default();
        self.project_snapshot(instances, cloud, now)
    }

    /// Project one instance catalog into the canonical snapshot shape.
    fn project_snapshot(
        &self,
        instances: Vec<CatalogInstance>,
        cloud: CloudStatus,
        now: i64,
    ) -> RuntimeSnapshot {
        let (channels, watches) = self.channel_summaries();
        let channel_counts = channel_counts_by_source(&channels);
        let client_counts = self.channel_registry.agent_client_counts();
        let watch_counts = watch_counts_by_source(&watches);
        let recent_errors = self.recent_errors();
        let mut sources: Vec<SourceStatus> = instances
            .into_iter()
            .map(|instance| {
                let product = instance.product_key;
                SourceStatus {
                    clients: if instance.connected {
                        client_counts.get(&instance.public_id).copied().unwrap_or(0) as u64
                    } else {
                        0
                    },
                    agent_id: Some(instance.public_id),
                    profile: instance.profile,
                    status: instance.availability,
                    conflict: instance.conflict,
                    sessions: instance.sessions,
                    last_seen_unix_ms: instance.last_seen_unix_ms,
                    channels: channel_counts.get(product.as_str()).copied().unwrap_or(0),
                    watches: watch_counts.get(product.as_str()).copied().unwrap_or(0),
                    product,
                    label: instance.label,
                    state: source_state(instance.connected, instance.availability),
                    // The catalog carries no attach timestamp and the
                    // diagnostics ring carries no source key, so these two stay
                    // absent instead of being synthesised from snapshot time.
                    last_attached_unix_ms: None,
                    last_error: None,
                }
            })
            .collect();
        if let Some(host) = host_source_status(&channels, &watches) {
            sources.push(host);
        }
        RuntimeSnapshot::at(
            now,
            BuildInfo::current(),
            cloud,
            sources,
            channels,
            watches,
            recent_errors,
        )
        .with_started_at(crate::runtime::process_started_at_unix_ms())
        .with_connected_clients(self.channel_registry.connected_client_count())
    }

    fn runtime_snapshot_response(
        &self,
        device: &DeviceId,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let snapshot = self.runtime_snapshot(device)?;
        let encoded = snapshot.to_json().map_err(|_| {
            (
                ErrorCode::Internal,
                "runtime snapshot could not be encoded".to_string(),
            )
        })?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::RuntimeSnapshot(
                whalerein_proto::RuntimeSnapshotView { snapshot: encoded },
            )),
            ..Default::default()
        })
    }

    /// Start the attachment reaper once. Safe to call from synchronous and
    /// asynchronous contexts; without a Tokio runtime it retries later.
    fn ensure_maintenance(&self) {
        if self.maintenance_started.swap(true, Ordering::SeqCst) {
            return;
        }
        let Ok(runtime) = tokio::runtime::Handle::try_current() else {
            self.maintenance_started.store(false, Ordering::SeqCst);
            return;
        };
        // Hold only a weak reference: the maintenance loop must never keep the
        // Hub (and its single-writer state lock) alive after the router drops.
        let hub = Arc::downgrade(&self.hub);
        let metrics = Arc::clone(&self.metrics);
        runtime.spawn(async move {
            run_attachment_maintenance(hub, metrics).await;
        });
    }

    /// Install the route proof. This is provisioning, not connectivity: it
    /// must never make the Host report Cloud ready before a CONNACK.
    pub fn set_cloud_route(&self, route: CloudRoute) {
        *self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(route);
        if self.relay_link.load(Ordering::SeqCst) == LINK_CONNECTING {
            if let Some(metrics) = self.hub_metrics() {
                metrics.set_cloud_state(CloudState::Connecting);
            }
        }
    }

    fn sync_channel_authority(&self) {
        let mut active = self
            .channel_authority
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        let current = self.hub.authority().map(|binding| binding.authority);
        if *active == current {
            return;
        }
        self.pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.pairing_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.completed_pairings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.session_authorities
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .clear();
        self.channel_registry.reset();
        self.waits.cancel_all();
        *active = current;
    }

    pub(crate) fn presence_counts(&self) -> (u32, u32) {
        self.sync_channel_authority();
        let agents = self.hub.shared_agent_count().unwrap_or_default();
        let clients = self.channel_registry.connected_client_count();
        (
            u32::try_from(agents).unwrap_or(u32::MAX),
            u32::try_from(clients).unwrap_or(u32::MAX),
        )
    }

    pub(crate) fn sign_readiness(&self, ready: &mut whalerein_proto::HostReady) {
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};

        let Some(binding) = self.hub.authority() else {
            return;
        };
        let route = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let route = route
            .as_ref()
            .filter(|_| binding.mode == ServiceMode::Cloud);
        if binding.mode == ServiceMode::Cloud && route.is_none() {
            return;
        }
        let now = crate::util::now_unix_ms();
        (ready.agent_count, ready.connected_clients) = self.presence_counts();
        ready.authority_id = hex::encode(sha256_bytes(
            format!(
                "whalerein/v2/readiness-scope|{}",
                binding.authority.as_str()
            )
            .as_bytes(),
        ));
        let display: String = ready
            .display_name
            .chars()
            .filter(|ch| !ch.is_control())
            .collect();
        let end = (0..=display.len().min(64))
            .rev()
            .find(|&offset| display.is_char_boundary(offset))
            .unwrap_or_default();
        ready.display_name = display[..end].trim().to_owned();
        let (node, incarnation) = if let Some(route) = route {
            ready.route_service = route.service.clone();
            ready.route_environment = route.environment.clone();
            ready.route_challenge.clone_from(&self.route_challenge);
            ready.route_generation = route.generation;
            (route.node_id.as_str(), route.incarnation.as_str())
        } else {
            ("", "")
        };
        let Ok(summary_at) = self.hub.store().record_summary(
            &ready.authority_id,
            ready.route_generation,
            ready.agent_count,
            ready.connected_clients,
            now,
        ) else {
            return;
        };
        ready.summary_at_unix_ms = summary_at;
        ready.route_signed_at_unix_ms = now;
        ready.connected_at_unix_ms = now;
        ready.identity_ed25519_public_key = self.identity.authorization_public_key().to_vec();
        ready.identity_pq_public_key = self.identity.pq_public_key().to_vec();
        let message = format!(
            "whalerein/v1/host-route|attach|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}|{}",
            ready.route_service,
            ready.route_environment,
            self.host_id,
            node,
            incarnation,
            ready.route_challenge,
            ready.route_generation,
            URL_SAFE_NO_PAD.encode(&ready.identity_pq_public_key),
            now,
            URL_SAFE_NO_PAD.encode(&ready.authority_id),
            URL_SAFE_NO_PAD.encode(&ready.display_name),
            ready.agent_count,
            ready.connected_clients,
            ready.summary_at_unix_ms,
        );
        let message = if ready.route_closing {
            message + "|closing"
        } else {
            message
        };
        let signature = self.identity.dual_signature(message.as_bytes());
        ready.route_signature = signature.ed25519().to_vec();
        ready.route_pq_signature = signature.ml_dsa65().to_vec();
    }

    /// Attach this broker connection's bounded event queue.
    pub(crate) fn set_outbox(
        &self,
        sender: mpsc::Sender<Outbound>,
        overflow: Arc<tokio::sync::Notify>,
    ) {
        let outbox = Outbox {
            sender,
            overflow,
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview_trace: self
                .preview_trace
                .get()
                .map(|capture| Arc::new(preview_trace::Queue::new(capture.clone()))),
        };
        *self
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outbox);
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub(super) fn fixture_outbox_preview_trace(&self) -> Option<Arc<preview_trace::Queue>> {
        self.outbox().and_then(|outbox| outbox.preview_trace)
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn enable_fixture_preview_trace(&self, key: [u8; 32]) {
        self.preview_trace
            .get_or_init(|| Arc::new(preview_trace::Capture::new(key)));
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn drain_fixture_preview_trace(&self) -> Option<serde_json::Value> {
        self.preview_trace.get().map(|capture| capture.drain())
    }

    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub fn fixture_preview_clock_ns(&self) -> u64 {
        preview_trace::monotonic_ns()
    }

    /// Attach the Access client used to resolve referenced request bodies.
    pub fn set_access(&self, access: crate::transport::access::AccessClient) {
        *self
            .access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(access);
        self.ensure_maintenance();
    }

    fn access(&self) -> Option<crate::transport::access::AccessClient> {
        self.access
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    /// Answer the internal HostClients probe with the Devices that currently
    /// hold a live Session observation lease. The body is a `HostClients`
    /// message; an empty body would be decoded as "no observing Device".
    fn host_clients(&self, request: &HostRequest) -> HostResult {
        let observing_device_ids = self
            .channel_registry
            .observing_device_ids(crate::util::now_unix_ms());
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        // The node-sync `host_clients` result reuses this message. A live
        // observation lease is the Host's per-device "connected" evidence, and
        // the Host answered, so presence is known rather than unavailable.
        let connected = observing_device_ids
            .iter()
            .map(|device_id| (device_id.clone(), true))
            .collect();
        result.result_body = whalerein_proto::HostClients {
            observing_device_ids,
            presence: "known".into(),
            connected,
        }
        .encode_to_vec();
        result
    }

    fn outbox(&self) -> Option<Outbox> {
        self.outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
    }

    pub fn host_id(&self) -> &str {
        &self.host_id
    }

    pub fn fingerprint(&self) -> String {
        self.identity.fingerprint()
    }

    /// Install the pinned Cloud authority verification key before MQTT starts.
    pub fn set_authority_public_key(&self, key: [u8; 32]) {
        *self
            .authority_public_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(key);
    }

    /// Handle one inbound `HostRequest`. `None` means the request is dropped
    /// without a result (a malformed self-status or an unknown device).
    pub async fn handle(&self, request: HostRequest) -> Option<HostResult> {
        self.handle_with_client_lease(request, None).await
    }

    pub(super) async fn handle_with_client_lease(
        &self,
        request: HostRequest,
        lease: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> Option<HostResult> {
        self.sync_channel_authority();
        self.ensure_maintenance();
        if validate_id(IdKind::Request, &request.request_id).is_err() {
            return None;
        }
        let kind = RequestKind::try_from(request.kind).ok()?;
        if kind == RequestKind::AccessReady {
            return None;
        }
        if request.protocol_version != APPLICATION_PROTOCOL {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "application protocol mismatch",
            ));
        }
        if request.relay_version != relay_version() {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "relay epoch is not 6",
            ));
        }
        if request.host_id != self.host_id {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "host mismatch",
            ));
        }
        let valid_scope = validate_id(IdKind::Host, &request.host_id).is_ok()
            && (request.device_id.is_empty()
                || validate_id(IdKind::Device, &request.device_id).is_ok())
            && (request.channel_id.is_empty()
                || validate_id(IdKind::Channel, &request.channel_id).is_ok())
            && validate_id(IdKind::Command, &request.command_id).is_ok();
        if !valid_scope {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "request scope contains an invalid identifier",
            ));
        }
        // The Broker's Message Expiry Interval is advisory to us: the Host
        // enforces the actual application deadline independently so a packet
        // already in flight at the deadline is never dispatched. Revocation is
        // the exception: an expired notice must still release access.
        if kind != RequestKind::Revocation
            && request_is_expired(request.expires_at_unix_ms, crate::util::now_unix_ms())
        {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "request expired",
            ));
        }
        match kind {
            RequestKind::Handshake => Some(self.handshake(request).await),
            RequestKind::Query | RequestKind::Command => Some(self.encrypted(request, lease).await),
            RequestKind::HostClients => Some(self.host_clients(&request)),
            RequestKind::Revocation => Some(self.revocation(request)),
            RequestKind::PairingClaim => Some(self.pairing(request).await),
            RequestKind::PairingAuthorize => Some(self.pairing(request).await),
            RequestKind::Authority => Some(self.authority(request)),
            RequestKind::SessionProof => Some(self.session_proof(request)),
            RequestKind::SelfStatus => Some(self.self_status(&request)),
            RequestKind::AccessReady => None,
            RequestKind::Unspecified => Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "unsupported request kind",
            )),
        }
    }

    /// Stage one Cloud-issued scoped authority for a managed Device session.
    /// The Host independently verifies the issuer signature and binds it to
    /// this Host before acknowledging it; Access must never treat a rejected
    /// permit as delivered.
    fn authority(&self, request: HostRequest) -> HostResult {
        use whalerein_proto::ScopedAuthority;
        let authority = match ScopedAuthority::decode(request.body.as_slice()) {
            Ok(authority) => authority,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "authority payload invalid",
                )
            }
        };
        let route = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let Some(route) = route else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unavailable,
                "cloud route is unavailable",
            );
        };
        // A staged permit may only be used by the exact Host, Device, App
        // session, workspace, service and serving route this process owns.
        // The signature proves Central issued it; this check proves it was
        // issued *for here*.
        let now = crate::util::now_unix_ms();
        if !authority_scope_matches(
            &self.host_id,
            &authority,
            &route,
            &request.device_id,
            &authority.session_id,
        ) || authority.expires_at_unix_ms <= now
            || authority.issued_at_unix_ms <= 0
            || authority.issued_at_unix_ms > now
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "authority scope invalid",
            );
        }
        let Some(key) = *self
            .authority_public_key
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unavailable,
                "authority verification key is unavailable",
            );
        };
        let canonical = authority_canonical(&authority);
        let Ok(signature) = <[u8; 64]>::try_from(authority.signature.as_slice()) else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "authority signature invalid",
            );
        };
        let Ok(key) = ed25519_dalek::VerifyingKey::from_bytes(&key) else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unavailable,
                "authority verification key invalid",
            );
        };
        if key
            .verify_strict(
                canonical.as_bytes(),
                &ed25519_dalek::Signature::from_bytes(&signature),
            )
            .is_err()
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "authority signature rejected",
            );
        }
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(authority.session_id.clone(), authority);
        self.reply_empty(&request, OnlineStatus::Succeeded)
    }

    fn session_proof(&self, request: HostRequest) -> HostResult {
        // The proof is only useful to a Host that consumes the managed session;
        // acknowledge a valid envelope so Access can stop retrying it. It never
        // grants a channel by itself.
        if whalerein_proto::SessionProof::decode(request.body.as_slice()).is_err() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "session proof payload invalid",
            );
        }
        self.reply_empty(&request, OnlineStatus::Succeeded)
    }

    async fn encrypted(
        &self,
        request: HostRequest,
        lease: Option<tokio::sync::watch::Receiver<bool>>,
    ) -> HostResult {
        if request_is_expired(request.expires_at_unix_ms, crate::util::now_unix_ms()) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "request expired",
            );
        }
        let mut body = request.body.clone();
        if body.is_empty() {
            let Some(reference) = request.body_reference.as_ref() else {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "request has no body",
                );
            };
            let Some(access) = self.access() else {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unavailable,
                    "referenced bodies are not configured",
                );
            };
            body = match access
                .fetch_relay_object(&reference.object_id, &self.identity)
                .await
            {
                Ok(bytes) => bytes,
                Err(_) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unavailable,
                        "referenced body is unavailable",
                    )
                }
            };
            if !reference.sha256.is_empty() {
                use sha2::Digest as _;
                let mut hasher = sha2::Sha256::new();
                hasher.update(&body);
                if hasher.finalize().as_slice() != reference.sha256.as_slice() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "referenced body digest mismatch",
                    );
                }
            }
            if reference.ciphertext_bytes != 0 && reference.ciphertext_bytes as usize != body.len()
            {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "referenced body length mismatch",
                );
            }
        }
        let device = match DeviceId::parse(request.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                );
            }
        };
        if self.device_revoked(&device, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "device revoked",
            );
        }
        // A managed App session that expects a proof is authorized only by an
        // installed, unexpired Cloud-signed authority for this exact Host,
        // Device, session, route and workspace. This runs before decrypting
        // the frame or touching any Hub state.
        if request.proof_expected {
            let denied = |detail: &str| {
                self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    detail,
                )
            };
            let session_id = request.device_session_id.trim();
            if session_id.is_empty() {
                return denied("session authority required");
            }
            let authority = self
                .session_authorities
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .get(session_id)
                .cloned();
            let Some(authority) = authority else {
                return denied("session authority required");
            };
            if request_is_expired(authority.expires_at_unix_ms, crate::util::now_unix_ms()) {
                return denied("session authority expired");
            }
            let route = self
                .cloud_route
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone();
            let Some(route) = route else {
                return denied("session authority is not bound to a route");
            };
            if !authority_scope_matches(
                &self.host_id,
                &authority,
                &route,
                &request.device_id,
                session_id,
            ) {
                return denied("session authority scope mismatch");
            }
        }
        let channel = match self.channel_registry.open_channel(
            &request.channel_id,
            &request.device_id,
            crate::util::now_unix_ms(),
        ) {
            Ok(channel) => channel,
            Err(error) => {
                let (code, detail) = channel_error(error);
                return self.reply(&request, OnlineStatus::Rejected, code, &detail);
            }
        };
        let frame = match EncryptedFrame::decode(body.as_slice()) {
            Ok(frame) => frame,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "body is not an EncryptedFrame",
                )
            }
        };
        let kind = RequestKind::try_from(request.kind).unwrap_or(RequestKind::Query);
        let aad = request_aad(&RequestAad {
            request_id: &request.request_id,
            host_id: &request.host_id,
            device_id: &request.device_id,
            kind,
            command_id: &request.command_id,
            expires_at_unix_ms: request.expires_at_unix_ms,
        });
        let plaintext = match channel.open_request(&frame, &aad) {
            Ok(plaintext) => plaintext,
            Err(CryptoError::RotationRequired | CryptoError::NonceExhausted) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::ChannelReplaced,
                    "channel rotation required",
                );
            }
            Err(CryptoError::Replay | CryptoError::Stale) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "duplicate or stale frame",
                )
            }
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "frame authentication failed",
                )
            }
        };
        let payload = match RequestPayload::decode(plaintext.as_slice()) {
            Ok(payload) => payload,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "body is not a RequestPayload",
                )
            }
        };
        self.persist_device_activity(&request.device_id, crate::util::now_unix_ms());
        let answer_pending = matches!(
            payload.payload,
            Some(request_payload::Payload::AnswerQuestion(_))
        );
        let dispatch = self.dispatch(&request, &device, payload);
        let response = if let Some(mut lease) = lease.filter(|_| answer_pending) {
            tokio::select! {
                biased;
                _ = lease.wait_for(|expired| *expired) => {
                    // Drop the open answer so the adapter releases its native
                    // claim. The admitted journal still fences replay if the
                    // source committed before its acknowledgement arrived.
                    return self.reply(&request, OnlineStatus::Unknown, ErrorCode::Unavailable, "client lease expired");
                }
                outcome = dispatch => outcome,
            }
        } else {
            dispatch.await
        };
        let response = match response {
            Ok(response) => response,
            Err((code, detail)) => {
                let mut result =
                    self.reply(&request, OnlineStatus::Failed, code, "operation failed");
                result.error_message = detail;
                return result;
            }
        };
        let sealed = match channel.seal_response(&aad, &response.encode_to_vec()) {
            Ok(frame) => frame,
            Err(CryptoError::RotationRequired | CryptoError::NonceExhausted) => {
                return self.reply(
                    &request,
                    OnlineStatus::Failed,
                    ErrorCode::ChannelReplaced,
                    "channel rotation required",
                );
            }
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Failed,
                    ErrorCode::Internal,
                    "response seal failed",
                )
            }
        };
        // An admitted or uncertain execution is not a confirmed success. The
        // sealed payload already carries `unavailable`; the outer status must
        // also say `unknown` so Access records the unconfirmed outcome instead
        // of persisting it as succeeded.
        let uncertain =
            response.error_code == ErrorCode::Unavailable as i32 && response.payload.is_none();
        let mut result = self.reply_empty(
            &request,
            if uncertain {
                OnlineStatus::Unknown
            } else {
                OnlineStatus::Succeeded
            },
        );
        if uncertain {
            result.error_code = response.error_code;
        }
        let sealed_bytes = sealed.encode_to_vec();
        if sealed_bytes.len() > result_inline_limit() {
            if let Some(access) = self.access() {
                let session = String::new();
                let object_expires_at = result_object_expires_at(
                    request.expires_at_unix_ms,
                    crate::util::now_unix_ms(),
                );
                match access
                    .upload_result_object(
                        &sealed_bytes,
                        &self.host_id,
                        &request.device_id,
                        &session,
                        &request.channel_id,
                        &request.request_id,
                        object_expires_at,
                        request.enrollment_generation,
                        &request.connection_ref,
                        &self.identity,
                    )
                    .await
                {
                    Ok(reference) => {
                        result.result_reference = Some(reference);
                        return result;
                    }
                    Err(AccessError::Rejected { status: 413 }) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Failed,
                            ErrorCode::PayloadTooLarge,
                            "result exceeds the Access object limit",
                        );
                    }
                    Err(error) => {
                        let reason = match error {
                            AccessError::Rejected { status } => format!("rejected:{status}"),
                            AccessError::Transport(_) => "transport".to_string(),
                            AccessError::InvalidBody => "invalid_body".to_string(),
                        };
                        crate::observe::logging::warn(
                            crate::observe::logging::LogFields::new(
                                "transport",
                                "result_object_upload_failed",
                            )
                            .with_error_code(&reason),
                            &format!(
                                "relay result object upload failed ({reason}, bytes={}); falling back to inline",
                                sealed_bytes.len()
                            ),
                        );
                    }
                }
            }
        }
        result.result_body = sealed_bytes;
        result
    }

    /// Router boundary for every query and command.
    ///
    /// The direct (non-routed-operation) queries are counted here. Routed
    /// operations are counted once inside [`Self::operation`], where the
    /// durable receipt distinguishes denied from rejected and failed.
    async fn dispatch(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let metric_kind = direct_operation_kind(&payload);
        let result = self.dispatch_payload(request, device, payload).await;
        if let Some(kind) = metric_kind {
            let outcome = match &result {
                Ok(_) => OperationOutcome::Confirmed,
                Err((code, _)) => outcome_for_error_code(*code),
            };
            self.record_operation_outcome(&kind, outcome);
        }
        result
    }

    async fn dispatch_payload(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: RequestPayload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let Some(kind) = payload.payload else {
            return Err((ErrorCode::InvalidArgument, "empty request payload".into()));
        };
        match kind {
            request_payload::Payload::Ping(Ping {
                client_time_unix_ms: _,
            }) => Ok(ResponsePayload {
                payload: Some(response_payload::Payload::Pong(Pong {
                    host_time_unix_ms: crate::util::now_unix_ms(),
                })),
                ..Default::default()
            }),
            request_payload::Payload::GetHostCapabilities(query) => {
                let operations = self
                    .hub
                    .agent_operations(device, &query.agent_id)
                    .map_err(hub_error)?;
                Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::HostCapabilities(
                        whalerein_proto::HostCapabilities {
                            model_catalog: operations.contains(&OperationKind::ListModels),
                            model_read: operations.contains(&OperationKind::ReadModel),
                            session_create: operations.contains(&OperationKind::CreateSession),
                            session_fork: operations.contains(&OperationKind::Fork),
                        },
                    )),
                    ..Default::default()
                })
            }
            request_payload::Payload::ListSources(_) => self.list_sources(device),
            request_payload::Payload::GetRuntimeSnapshot(_) => {
                self.runtime_snapshot_response(device)
            }
            request_payload::Payload::ListSessions(list) => self.list_sessions(device, list).await,
            request_payload::Payload::WatchSession(watch) => {
                self.watch_session(request, device, watch).await
            }
            request_payload::Payload::WaitSession(wait) => {
                self.wait_session(request, device, wait).await
            }
            request_payload::Payload::ReadWaitState(read) => {
                self.read_wait_state(device, read).await
            }
            request_payload::Payload::CancelSessionWait(cancel) => {
                self.cancel_session_wait(request, cancel)
            }
            request_payload::Payload::UnwatchSession(unwatch) => {
                self.unwatch_session(request, &unwatch)
            }
            request_payload::Payload::CheckVersions(check) => {
                self.check_versions(request, device, check).await
            }
            request_payload::Payload::GetSession(get) => self.get_session(device, get),
            request_payload::Payload::ReadMessageReply(reply) => {
                self.read_message_reply(device, reply).await
            }
            request_payload::Payload::ReadPendingQueue(read) => {
                self.operation(
                    request,
                    device,
                    request_payload::Payload::ReadPendingQueue(read),
                )
                .await
            }
            request_payload::Payload::GetCommandResult(get) => self.get_command_result(device, get),
            request_payload::Payload::ReadSessionModel(read) => {
                self.read_session_model(device, read).await
            }
            request_payload::Payload::ListApprovals(list) => {
                self.list_approvals(device, list).await
            }
            request_payload::Payload::ListQuestions(list) => {
                self.list_questions(device, list).await
            }
            request_payload::Payload::GetQuestion(get) => self.get_question(device, get).await,
            request_payload::Payload::CancelQuestionAnswer(cancel) => {
                self.cancel_question_answer(device, cancel)
            }
            request_payload::Payload::GetApproval(get) => self.get_approval(device, get),
            other => match other {
                request_payload::Payload::OpenAttachment(open) => {
                    self.attachment_open(device, &request.channel_id, &request.trace_id, open)
                        .await
                }
                other => self.operation(request, device, other).await,
            },
        }
    }

    fn get_command_result(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetCommandResult,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let row = self
            .hub
            .command_result(device, &request.command_id)
            .map_err(hub_error)?;
        let Some(row) = row else {
            return Ok(ResponsePayload {
                payload: Some(response_payload::Payload::CommandResult(
                    whalerein_proto::CommandResult {
                        found: false,
                        status: whalerein_proto::OnlineStatus::Unknown as i32,
                        ..Default::default()
                    },
                )),
                ..Default::default()
            });
        };
        let (status, error_code) = match row.state {
            crate::store::JournalState::Confirmed => (
                whalerein_proto::OnlineStatus::Succeeded,
                ErrorCode::Unspecified,
            ),
            crate::store::JournalState::Rejected => (
                whalerein_proto::OnlineStatus::Rejected,
                error_code_for(row.code.as_deref()),
            ),
            crate::store::JournalState::Denied => (
                whalerein_proto::OnlineStatus::Rejected,
                error_code_for(row.detail.as_deref()),
            ),
            crate::store::JournalState::FailedBeforeDispatch => (
                whalerein_proto::OnlineStatus::Failed,
                error_code_for(row.code.as_deref()),
            ),
            crate::store::JournalState::Admitted | crate::store::JournalState::Unknown => (
                whalerein_proto::OnlineStatus::Unknown,
                ErrorCode::Unspecified,
            ),
        };
        let result_payload = if status == whalerein_proto::OnlineStatus::Succeeded {
            // A confirmed lifecycle command recovers the same receipt the
            // original reply carried; a generic CommandAccepted would make a
            // successful create/fork look unconfirmed to the caller.
            lifecycle_result_payload(&row)
                .or_else(|| {
                    if row.kind != OperationKind::AnswerQuestion.wire_code() {
                        return None;
                    }
                    let result = serde_json::from_str(row.result.as_deref()?).ok()?;
                    question::receipt_payload(&result).map(|response| response.encode_to_vec())
                })
                .or_else(|| {
                    if row.kind != OperationKind::SetModel.wire_code() {
                        return None;
                    }
                    let result = serde_json::from_str(row.result.as_deref()?).ok()?;
                    model_selection_payload(&result).map(|response| response.encode_to_vec())
                })
                .unwrap_or_else(|| {
                    ResponsePayload {
                        payload: Some(response_payload::Payload::CommandAccepted(
                            whalerein_proto::CommandAccepted {
                                message_id: row.operation_id.clone(),
                                delivery_id: row.operation_id.clone(),
                            },
                        )),
                        ..Default::default()
                    }
                    .encode_to_vec()
                })
        } else {
            Vec::new()
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::CommandResult(
                whalerein_proto::CommandResult {
                    found: true,
                    status: status as i32,
                    result_payload,
                    error_code: error_code as i32,
                },
            )),
            ..Default::default()
        })
    }

    async fn list_approvals(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ListApprovals,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = if request.session_id.is_empty() {
            None
        } else {
            Some(
                PublicSessionId::from_hex(&request.session_id)
                    .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?,
            )
        };
        let approvals = self
            .hub
            .approvals(device, session.as_ref())
            .await
            .map_err(hub_error)?
            .into_iter()
            .map(proto_approval)
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::ApprovalList(
                whalerein_proto::ApprovalList { approvals },
            )),
            ..Default::default()
        })
    }

    fn get_approval(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetApproval,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let id = PublicApprovalId::from_hex(&request.approval_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid approval id".into()))?;
        let approval = self.hub.approval(device, &id).map_err(hub_error)?;
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::Approval(proto_approval(
                approval,
            ))),
            ..Default::default()
        })
    }

    fn get_session(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let id = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        for instance in catalog.instances {
            let Ok(list) = self.hub.sessions(device, &instance.public_id) else {
                continue;
            };
            if let Some(session) = list
                .sessions
                .into_iter()
                .find(|session| session.session_id == id)
            {
                return Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::SessionInfo(proto_session(
                        &instance.public_id,
                        &instance.capabilities,
                        list.availability == crate::Availability::Online,
                        session,
                    ))),
                    ..Default::default()
                });
            }
        }
        Err((ErrorCode::NotFound, "session not found".into()))
    }

    async fn read_session_model(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ReadSessionModel,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let operation = RoutedOperation {
            operation_id: hex::encode(crate::util::random_bytes(16)),
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target: OperationTarget::Session(session),
            kind: OperationKind::ReadModel,
            payload: OperationPayload::None,
            deadline_ms: 30_000,
        };
        let receipt = self
            .hub
            .dispatch(device, operation)
            .await
            .map_err(hub_error)?;
        if receipt.state != ReceiptState::Confirmed {
            return Err((
                error_code_for(receipt.detail.as_deref()),
                receipt
                    .detail
                    .unwrap_or_else(|| "session state is unavailable".into()),
            ));
        }
        let state: Option<crate::RuntimeState> = receipt
            .result
            .and_then(|value| serde_json::from_value(value).ok());
        let model = match state {
            Some(state) => match state.model_read {
                Some(model) => whalerein_proto::SessionModel {
                    pending: model.pending.map(model_choice),
                    last_used: model.last_used.map(model_choice),
                    default_selection: model.default_selection.map(model_choice),
                    default_is_fallback: model.default_is_fallback,
                    next: model.next.map(model_choice),
                    pending_known: model.pending_known,
                },
                None => whalerein_proto::SessionModel {
                    next: state.selected_model.map(|model| {
                        let (provider, model) = model
                            .split_once('/')
                            .map(|(provider, model)| (provider.to_string(), model.to_string()))
                            .unwrap_or_else(|| (String::new(), model));
                        whalerein_proto::ModelChoice {
                            provider,
                            model,
                            effort: state.selected_effort,
                        }
                    }),
                    ..Default::default()
                },
            },
            None => whalerein_proto::SessionModel::default(),
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionModel(model)),
            ..Default::default()
        })
    }

    async fn read_message_reply(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ReadMessageReply,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        // The read is a routed operation so authorization, session visibility
        // and capability negotiation stay identical to every other query.
        let operation = RoutedOperation {
            operation_id: hex::encode(crate::util::random_bytes(16)),
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target: OperationTarget::Session(session.clone()),
            kind: OperationKind::ReadMessageReply,
            payload: OperationPayload::MessageReply {
                submitted: request.submitted_message_id.clone(),
            },
            deadline_ms: 30_000,
        };
        let receipt = self
            .hub
            .dispatch(device, operation)
            .await
            .map_err(hub_error)?;
        if receipt.state != ReceiptState::Confirmed {
            return Err((
                error_code_for(receipt.detail.as_deref()),
                receipt
                    .detail
                    .unwrap_or_else(|| "message reply is unavailable".into()),
            ));
        }
        let value = receipt
            .result
            .ok_or((ErrorCode::Internal, "message reply result missing".into()))?;
        let evidence: crate::types::MessageReplyEvidence = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "message reply result invalid".into()))?;
        let mut committed = None;
        let mut pending_input = Vec::new();
        let state = match evidence {
            crate::types::MessageReplyEvidence::Pending => {
                whalerein_proto::MessageReplyState::MessageReplyPending
            }
            crate::types::MessageReplyEvidence::Committed {
                message_id,
                source_locator,
                ..
            } => {
                committed = Some(whalerein_proto::CommittedMessageRef {
                    session: Some(whalerein_proto::SessionKey {
                        host_id: self.host_id.clone(),
                        session_id: session.as_str().to_string(),
                    }),
                    message_id,
                    source_locator,
                    // Exact history is served from the Hub projection. The
                    // source locator is evidence, but its projection is local.
                    projection_id: WATCH_PROJECTION.into(),
                });
                whalerein_proto::MessageReplyState::MessageReplyCommitted
            }
            crate::types::MessageReplyEvidence::InputRequired { kinds } => {
                pending_input = kinds
                    .into_iter()
                    .map(|kind| {
                        let kind = match kind {
                            crate::types::MessageInputKind::Approval => {
                                whalerein_proto::InputKind::InputApproval
                            }
                            crate::types::MessageInputKind::Question => {
                                whalerein_proto::InputKind::InputQuestion
                            }
                            crate::types::MessageInputKind::Other => {
                                whalerein_proto::InputKind::InputOther
                            }
                        };
                        kind as i32
                    })
                    .collect();
                whalerein_proto::MessageReplyState::MessageReplyInputRequired
            }
            crate::types::MessageReplyEvidence::Uncertain => {
                whalerein_proto::MessageReplyState::MessageReplyUncertain
            }
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::MessageReply(
                whalerein_proto::MessageReply {
                    session_id: request.session_id,
                    submitted_message_id: request.submitted_message_id,
                    state: state as i32,
                    committed,
                    pending_input,
                },
            )),
            ..Default::default()
        })
    }

    fn queue_response(
        &self,
        receipt: &crate::OperationReceipt,
        device: &str,
        session: Option<&PublicSessionId>,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let value = receipt
            .result
            .clone()
            .ok_or((ErrorCode::Internal, "queue result missing".into()))?;
        let snapshot: crate::QueueSnapshot = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "queue result invalid".into()))?;
        let scope = self.attachment_scope(device, session, receipt.instance.as_deref())?;
        let items = snapshot
            .entries
            .into_iter()
            .map(|entry| {
                let blocks = history_blocks(entry.text, entry.blocks, &|native| {
                    self.seal_attachment(&scope, native)
                });
                whalerein_proto::PendingQueueItem {
                    item_id: entry.native_id,
                    placement: match entry.placement {
                        crate::QueuePlacement::Queued => {
                            whalerein_proto::QueuePlacement::Queued as i32
                        }
                        crate::QueuePlacement::Steering => {
                            whalerein_proto::QueuePlacement::Steering as i32
                        }
                        crate::QueuePlacement::Context => {
                            whalerein_proto::QueuePlacement::Context as i32
                        }
                        crate::QueuePlacement::Unspecified => {
                            whalerein_proto::QueuePlacement::Unspecified as i32
                        }
                    },
                    delivery_id: entry.delivery_id.unwrap_or_default(),
                    blocks,
                    actions: entry
                        .actions
                        .into_iter()
                        .map(|action| match action {
                            crate::QueueAction::Edit => whalerein_proto::QueueAction::Edit as i32,
                            crate::QueueAction::Remove => {
                                whalerein_proto::QueueAction::Remove as i32
                            }
                            crate::QueueAction::Promote => {
                                whalerein_proto::QueueAction::Promote as i32
                            }
                        })
                        .collect(),
                }
            })
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::PendingQueue(
                whalerein_proto::PendingQueue {
                    session_id: session
                        .map(|id| id.as_str().to_string())
                        .unwrap_or_default(),
                    available: snapshot.available,
                    running: snapshot.running,
                    items,
                },
            )),
            ..Default::default()
        })
    }

    fn attachment_scope(
        &self,
        device: &str,
        session: Option<&PublicSessionId>,
        instance: Option<&str>,
    ) -> Result<crate::transport::attachment_handle::AttachmentScope, (ErrorCode, String)> {
        let authority = self
            .hub
            .authority()
            .ok_or((ErrorCode::Unavailable, "host authority is not ready".into()))?;
        let instance = instance
            .map(str::to_string)
            .or_else(|| {
                let device = DeviceId::parse(device).ok()?;
                self.hub
                    .session_instance(device.as_str(), session?.as_str())
                    .ok()
            })
            .unwrap_or_default();
        Ok(crate::transport::attachment_handle::AttachmentScope {
            host_id: self.host_id.clone(),
            authority: authority.authority.as_str().to_string(),
            instance,
            session: session
                .map(|id| id.as_str().to_string())
                .unwrap_or_default(),
            device: device.to_string(),
        })
    }

    fn seal_attachment(
        &self,
        scope: &crate::transport::attachment_handle::AttachmentScope,
        native: &crate::NativeAttachmentRef,
    ) -> String {
        crate::transport::attachment_handle::seal(
            &self.identity,
            scope,
            native,
            crate::util::now_unix_ms() + self.attachment_ttl_ms,
        )
    }

    fn history_response(
        &self,
        receipt: &crate::OperationReceipt,
        device: &str,
        read: &whalerein_proto::HistoryRead,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let value = receipt
            .result
            .clone()
            .ok_or((ErrorCode::Internal, "history result missing".into()))?;
        let mut page: crate::HistoryPage = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "history result invalid".into()))?;
        if let Some(exact) = &read.exact {
            page.messages
                .retain(|message| message.message_id == exact.message_id);
            if page.messages.is_empty() {
                return Err((ErrorCode::NotFound, "message is not committed".into()));
            }
        } else {
            page.messages.truncate(if read.max_messages == 0 {
                100
            } else {
                read.max_messages as usize
            });
        }
        let session_id = receipt
            .session
            .as_ref()
            .map(|session| session.as_str().to_string())
            .unwrap_or_default();
        let session = whalerein_proto::SessionKey {
            host_id: self.host_id.clone(),
            session_id,
        };
        let scope = self.attachment_scope(
            device,
            receipt.session.as_ref(),
            receipt.instance.as_deref(),
        )?;
        let changes = page
            .messages
            .into_iter()
            .map(|message| history_change(message, &|native| self.seal_attachment(&scope, native)))
            .collect::<Vec<_>>();
        let continuation = page.next_cursor.map(|cursor| cursor.0);
        let default_end = if changes.is_empty() {
            "history-start"
        } else {
            "history-end"
        };
        let end = continuation
            .as_deref()
            .or(page.head_cursor.as_ref().map(|head| head.0.as_str()))
            .unwrap_or(default_end);
        let cut = page
            .head_cursor
            .as_ref()
            .map_or(end, |head| head.0.as_str());
        if !read.cut_cursor.is_empty() && read.cut_cursor != cut {
            return Err((
                ErrorCode::SnapshotRequired,
                "source history cut changed".into(),
            ));
        }
        let (start, end) = if read.page.is_some() {
            // A reverse page attests the fixed head, and from_cursor is the
            // token for the next older page. Forward snapshots stage instead.
            (continuation.as_deref().unwrap_or("history-start"), cut)
        } else if read.after_cursor.is_empty() {
            ("history-start", end)
        } else {
            (read.after_cursor.as_str(), end)
        };
        let mut response = whalerein_proto::HistoryPage {
            session: Some(session),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: start.into(),
                to_cursor: end.into(),
                batch_id: receipt.operation_id.clone(),
                changes,
                projection_id: WATCH_PROJECTION.into(),
            }),
            cut_cursor: cut.into(),
            complete: page.complete,
            snapshot: read.snapshot,
            continuation: continuation.unwrap_or_default(),
            projection_id: WATCH_PROJECTION.into(),
            source: whalerein_proto::HistorySource::Online as i32,
        };
        if fit_history_page(&mut response, read.max_bytes as usize) {
            return Err((
                ErrorCode::PayloadTooLarge,
                "history page exceeds max_bytes without dropping a message".into(),
            ));
        }
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::HistoryPage(response)),
            ..Default::default()
        })
    }

    fn list_sources(&self, device: &DeviceId) -> Result<ResponsePayload, (ErrorCode, String)> {
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        // Every checked instance advances its own visibility generation, so the
        // catalog must report the greatest generation in force. Taking the
        // first row would hide a change to any later instance.
        let generation = catalog
            .instances
            .iter()
            .map(|instance| instance.visibility_generation)
            .max()
            .unwrap_or(0);
        let counts = self.channel_registry.agent_client_counts();
        let instances = catalog
            .instances
            .into_iter()
            .map(|instance| SourceInstance {
                clients: if instance.connected {
                    counts.get(&instance.public_id).copied().unwrap_or(0) as u64
                } else {
                    0
                },
                agent_id: instance.public_id,
                product: instance.product_key,
                name: instance.label,
                profile: instance.profile,
                status: instance.availability.as_str().into(),
                conflict: instance.conflict,
                sessions: instance.sessions,
                last_seen_unix_ms: instance.last_seen_unix_ms,
                current_instance_id: instance.current_instance_id,
                availability: match instance.availability {
                    Availability::Online => SourceAvailability::SourceOnline as i32,
                    Availability::Offline
                    | Availability::Conflict
                    | Availability::IdentityUnstable => SourceAvailability::SourceOffline as i32,
                    Availability::Stale => SourceAvailability::SourceStale as i32,
                },
                capabilities: Some(source_capabilities(&instance.capabilities)),
                checked: true,
                store_scope: match instance.store {
                    crate::StoreKind::Isolated => "isolated".into(),
                    crate::StoreKind::Shared { .. } => "shared".into(),
                },
            })
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SourceCatalog(SourceCatalog {
                visibility_generation: generation,
                instances,
                routing_version: ROUTING_VERSION,
            })),
            ..Default::default()
        })
    }

    async fn list_sessions(
        &self,
        device: &DeviceId,
        request: ListSessions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let catalog = self.hub.catalog(device).map_err(hub_error)?;
        let instance = match request.instance_id.as_deref() {
            Some(id) => catalog
                .instances
                .iter()
                .find(|instance| instance.public_id == id)
                .ok_or((
                    ErrorCode::InstanceUnavailable,
                    "instance unavailable".into(),
                ))?,
            None => match catalog.instances.len() {
                0 => return Err((ErrorCode::InstanceUnavailable, "no instance".into())),
                1 => &catalog.instances[0],
                _ => {
                    return Err((
                        ErrorCode::SelectionRequired,
                        "multiple instances require a selection".into(),
                    ));
                }
            },
        };
        let public_id = instance.public_id.clone();
        let capabilities = instance.capabilities.clone();
        // A remote query must not return a stale, never-populated inventory.
        // Refresh the checked instance before reading the cached projection;
        // a transient refresh failure still serves the last known page.
        let _ = self.hub.refresh_inventory(&public_id).await;
        let list = self.hub.sessions(device, &public_id).map_err(hub_error)?;
        // Keep one page comfortably inside the encrypted MQTT packet budget.
        let limit = match request.limit {
            0 => 200usize,
            value => (value as usize).clamp(1, 200),
        };
        // Inventory order follows `updated_at`, so a source event between two
        // pages can resequence the list. A cursor therefore carries the digest
        // of the exact snapshot it came from; a changed snapshot is reported
        // instead of resuming at a shifted position and omitting sessions.
        let snapshot = session_snapshot_digest(&public_id, &list.sessions);
        let start = match request
            .cursor
            .as_deref()
            .filter(|cursor| !cursor.is_empty())
        {
            None => 0,
            Some(cursor) => {
                let Some((cursor_snapshot, last_session)) = decode_session_cursor(cursor) else {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session page cursor is stale".into(),
                    ));
                };
                if cursor_snapshot != snapshot {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session inventory changed between pages".into(),
                    ));
                }
                let Some(position) = list
                    .sessions
                    .iter()
                    .position(|session| session.session_id.as_str() == last_session)
                else {
                    return Err((
                        ErrorCode::SnapshotRequired,
                        "session page position is stale".into(),
                    ));
                };
                position + 1
            }
        };
        let end = start.saturating_add(limit).min(list.sessions.len());
        let page = &list.sessions[start.min(list.sessions.len())..end];
        let next_cursor = if end < list.sessions.len() {
            page.last()
                .map(|session| encode_session_cursor(&snapshot, session.session_id.as_str()))
        } else {
            None
        };
        let agent_available = list.availability == crate::Availability::Online;
        let sessions = page
            .iter()
            .cloned()
            .map(|session| proto_session(&public_id, &capabilities, agent_available, session))
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionList(SessionList {
                sessions,
                next_cursor,
            })),
            ..Default::default()
        })
    }

    #[cfg(feature = "test-support")]
    pub fn fixture_limit_answer_deadline(&self, timeout_ms: u64) -> crate::HubResult<()> {
        if !(1..=30_000).contains(&timeout_ms) {
            return Err(crate::HubError::InvalidRequest(
                "invalid fixture answer deadline".into(),
            ));
        }
        self.fixture_answer_limit_ms
            .store(timeout_ms, Ordering::Relaxed);
        Ok(())
    }

    async fn operation(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: request_payload::Payload,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let history = match &payload {
            request_payload::Payload::ReadHistory(read) => Some(read.clone()),
            _ => None,
        };
        let (kind, target, payload) = map_operation(payload)?;
        if let Some(read) = &history {
            if !read.snapshot && !read.after_cursor.is_empty() {
                // Adapter history reads are recent/backward pages, not deltas.
                // A guessed predecessor would silently bridge a missing range.
                self.hub
                    .session_instance(device.as_str(), &read.session_id)
                    .map_err(hub_error)?;
                return Err((
                    ErrorCode::SnapshotRequired,
                    "forward history requires a fresh snapshot".into(),
                ));
            }
        }
        let metric_kind = kind.clone();
        let is_queue_list = kind == OperationKind::QueueList;
        let queue_session = match &target {
            OperationTarget::Session(session) => Some(session.clone()),
            _ => None,
        };
        let is_answer = kind == OperationKind::AnswerQuestion;
        let is_models = kind == OperationKind::ListModels;
        let is_model_selection = kind == OperationKind::SetModel;
        let is_create = kind == OperationKind::CreateSession;
        let is_fork = kind == OperationKind::Fork;
        let operation = RoutedOperation {
            operation_id: if request.command_id.is_empty() {
                request.request_id.clone()
            } else {
                request.command_id.clone()
            },
            protocol_version: CURRENT_PROTOCOL_VERSION,
            target,
            kind,
            payload,
            deadline_ms: if is_answer {
                let deadline = request
                    .expires_at_unix_ms
                    .saturating_sub(crate::util::now_unix_ms())
                    .clamp(1, 30_000) as u64;
                #[cfg(feature = "test-support")]
                let deadline = deadline.min(self.fixture_answer_limit_ms.load(Ordering::Relaxed));
                deadline
            } else {
                30_000
            },
        };
        let receipt = match self.hub.dispatch(device, operation).await {
            Ok(receipt) => receipt,
            Err(error) => {
                let mapped = hub_error(error);
                self.record_operation_outcome(&metric_kind, outcome_for_error_code(mapped.0));
                return Err(mapped);
            }
        };
        self.record_operation_outcome(&metric_kind, outcome_for_receipt_state(receipt.state));
        if is_create && receipt.state == ReceiptState::Rejected {
            let reason = match receipt.detail.as_deref() {
                Some("create_workspace_not_found") => Some("WORKSPACE_NOT_FOUND"),
                Some("create_preset_not_found") => Some("PRESET_NOT_FOUND"),
                _ => None,
            };
            if let Some(reason) = reason {
                return Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::LifecycleReceipt(
                        whalerein_proto::LifecycleReceipt {
                            operation: "create".into(),
                            disposition: whalerein_proto::LifecycleDisposition::Failed as i32,
                            operation_id: receipt.operation_id.clone(),
                            phase: "PREFLIGHT".into(),
                            reason_code: reason.into(),
                            retryable: true,
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                });
            }
        }
        if is_fork {
            use whalerein_proto::LifecycleDisposition;
            let incomplete = match receipt.state {
                ReceiptState::Rejected
                    if receipt.detail.as_deref() == Some("source_no_complete_turn") =>
                {
                    Some((LifecycleDisposition::Failed, "SOURCE_NO_COMPLETE_TURN"))
                }
                ReceiptState::Unknown => {
                    Some((LifecycleDisposition::Unknown, "NATIVE_OUTCOME_UNCERTAIN"))
                }
                _ => None,
            };
            if let (Some((disposition, reason)), Some(parent)) =
                (incomplete, queue_session.as_ref())
            {
                // A persisted uncertain result is actionable via its parent.
                // An admitted operation still needs command-result recovery.
                return Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::LifecycleReceipt(
                        whalerein_proto::LifecycleReceipt {
                            operation: "fork".into(),
                            disposition: disposition as i32,
                            operation_id: receipt.operation_id.clone(),
                            phase: "NATIVE".into(),
                            reason_code: reason.into(),
                            reconcile_mode: "PARENT_SESSION_ID".into(),
                            reconcile_key: parent.as_str().into(),
                            ..Default::default()
                        },
                    )),
                    ..Default::default()
                });
            }
        }
        match receipt.state {
            ReceiptState::Confirmed => {
                if let Some(session) = queue_session.as_ref() {
                    if let Some(agent) = self.hub.session_agent_id(session) {
                        self.channel_registry.associate_session(
                            &request.channel_id,
                            session.as_str(),
                            agent,
                        );
                    }
                }
                if is_queue_list {
                    return self.queue_response(&receipt, device.as_str(), queue_session.as_ref());
                }
                if let Some(read) = &history {
                    return self.history_response(&receipt, device.as_str(), read);
                }
                if is_answer {
                    if let Some(response) =
                        receipt.result.as_ref().and_then(question::receipt_payload)
                    {
                        return Ok(response);
                    }
                }
                if is_create || is_fork {
                    let operation = if is_fork { "fork" } else { "create" };
                    return receipt
                        .result
                        .as_ref()
                        .and_then(|result| {
                            lifecycle_response(operation, &receipt.operation_id, result)
                        })
                        .ok_or((ErrorCode::Internal, "missing lifecycle receipt".into()));
                }
                if is_models {
                    let catalog: crate::ModelCatalog = receipt
                        .result
                        .clone()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .unwrap_or_default();
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::ModelCatalog(model_catalog(
                            catalog,
                        ))),
                        ..Default::default()
                    });
                }
                if is_model_selection {
                    if let Some(response) =
                        receipt.result.as_ref().and_then(model_selection_payload)
                    {
                        return Ok(response);
                    }
                }
                Ok(ResponsePayload {
                    payload: Some(response_payload::Payload::CommandAccepted(
                        whalerein_proto::CommandAccepted {
                            message_id: receipt.operation_id.clone(),
                            delivery_id: receipt.operation_id.clone(),
                        },
                    )),
                    ..Default::default()
                })
            }
            ReceiptState::Rejected | ReceiptState::Denied | ReceiptState::FailedBeforeDispatch => {
                Err((
                    error_code_for(receipt.detail.as_deref()),
                    receipt
                        .detail
                        .unwrap_or_else(|| "operation rejected".into()),
                ))
            }
            ReceiptState::Admitted | ReceiptState::Unknown => Ok(ResponsePayload {
                error_code: ErrorCode::Unavailable as i32,
                error_detail: "operation outcome is uncertain".into(),
                ..Default::default()
            }),
        }
    }

    fn revocation(&self, request: HostRequest) -> HostResult {
        // Revocation notices are authoritative. Decode before registering in
        // flight so a malformed frame cannot poison a replay batch.
        let notice = match whalerein_proto::RevocationNotice::decode(request.body.as_slice()) {
            Ok(notice) => notice,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "revocation notice invalid",
                )
            }
        };
        // Register before waiting for the apply lock. A final notice that wins
        // the lock while an earlier notice is queued still sees it in flight
        // and cannot open the gate.
        let ticket_epoch = self.revocation_gate.enter();
        let mut batch = self.revocation_gate.lock();
        let result = self.apply_revocation_notice(&request, &notice);
        let succeeded = result.status == OnlineStatus::Succeeded as i32;
        self.revocation_gate
            .record(&mut batch, ticket_epoch, notice.r#final, succeeded);
        drop(batch);
        // Only the last in-flight notice of a fully successful batch opens the
        // gate. A failed apply keeps it closed for an authoritative replay.
        if self.revocation_gate.leave() {
            self.set_revocations_pending(false);
        }
        result
    }

    /// Apply one decoded revocation notice while the caller holds the apply
    /// lock. Returns a rejected result on every persistence/revoke failure so
    /// the batch can never be considered complete.
    fn apply_revocation_notice(
        &self,
        request: &HostRequest,
        notice: &whalerein_proto::RevocationNotice,
    ) -> HostResult {
        // Record the Device and grant generation durably, revoke the active
        // Host grant, then drop the channels/watches bound to the listed
        // devices. A partial or failed apply keeps the revocation gate closed
        // so Access replays the authoritative list instead of trusting an ack.
        let authority = match self.hub.authority() {
            Some(binding) => binding.authority.as_str().to_string(),
            None => {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unavailable,
                    "service authority is unavailable",
                )
            }
        };
        let now = crate::util::now_unix_ms();
        let revoked_at = if notice.revoked_at_unix_ms != 0 {
            notice.revoked_at_unix_ms
        } else {
            now
        };
        let store = self.hub.store();
        let mut seen = std::collections::HashSet::new();
        let mut revoked_devices: Vec<String> = Vec::new();
        for device in &notice.device_ids {
            if !seen.insert(device.as_str()) {
                continue;
            }
            // The notice names the grant generation being revoked. A notice
            // older than the generation this Host installed is a stale replay:
            // acknowledge it and keep its watermark, but never revoke the
            // repaired grant or tear down its peer/channel/watch.
            let generation = notice
                .grant_generations
                .get(device)
                .copied()
                .map(|value| i64::try_from(value).unwrap_or(i64::MAX))
                .unwrap_or(0);
            let installed = match store.installed_generation(&authority, device) {
                Ok(installed) => installed,
                Err(_) => {
                    self.record_diagnostic(
                        "revocation_apply_failed",
                        ErrorLayer::Router,
                        "installed grant generation lookup failed",
                    );
                    return self.reply(
                        request,
                        OnlineStatus::Rejected,
                        ErrorCode::Internal,
                        "revocation could not be applied",
                    );
                }
            };
            let stale = installed.is_some_and(|installed| generation < installed);
            if !stale {
                let active = match store.active_grant_for_device(&authority, device) {
                    Ok(active) => active,
                    Err(_) => {
                        self.record_diagnostic(
                            "revocation_apply_failed",
                            ErrorLayer::Router,
                            "revocation store lookup failed",
                        );
                        return self.reply(
                            request,
                            OnlineStatus::Rejected,
                            ErrorCode::Internal,
                            "revocation could not be applied",
                        );
                    }
                };
                if let Some(grant) = active {
                    if let Err(error) = self.hub.revoke_grant(&grant.grant_id, "revocation_notice")
                    {
                        let (code, detail) = hub_error(error);
                        self.record_diagnostic(
                            "revocation_apply_failed",
                            ErrorLayer::Router,
                            detail.clone(),
                        );
                        return self.reply(request, OnlineStatus::Rejected, code, &detail);
                    }
                }
            }
            if store
                .record_revocation(
                    &authority,
                    device,
                    generation,
                    &notice.replay_id,
                    revoked_at,
                    now,
                )
                .is_err()
            {
                self.record_diagnostic(
                    "revocation_apply_failed",
                    ErrorLayer::Router,
                    "revocation could not be persisted",
                );
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Internal,
                    "revocation could not be applied",
                );
            }
            if stale {
                continue;
            }
            // A revoked Device keeps no Noise key even when no active grant
            // row remains to revoke.
            let _ = store.delete_transport_peer(&authority, device);
            revoked_devices.push(device.clone());
        }
        // Only generations actually revoked may lose their live transport
        // state. A stale replay leaves the repaired channel and watch intact.
        self.channel_registry.revoke_devices(&revoked_devices);
        self.waits.cancel_devices(&revoked_devices);
        self.forget_session_authorities_for(&revoked_devices);
        // A revoked grant must not keep byte-bearing attachment objects
        // readable. Clean up out of band so the ack stays immediate.
        for device in &revoked_devices {
            if let Ok(runtime) = tokio::runtime::Handle::try_current() {
                let hub = Arc::clone(&self.hub);
                let identity = self.identity.clone();
                let host_id = self.host_id.clone();
                let access = self.access();
                let verify_cache = Arc::clone(&self.verify_cache);
                let device = device.clone();
                runtime.spawn(async move {
                    let Some(binding) = hub.authority() else {
                        return;
                    };
                    purge_device_attachments_with(
                        &hub,
                        &binding.authority,
                        access.as_ref(),
                        &identity,
                        &host_id,
                        &device,
                        &verify_cache,
                    )
                    .await;
                });
            }
        }
        let ack = whalerein_proto::RevocationAck {
            replay_id: notice.replay_id.clone(),
            device_ids: notice.device_ids.clone(),
        };
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        result.result_body = ack.encode_to_vec();
        result
    }

    pub(crate) fn close_device_connection(&self, device_id: &str, connection_ref: &str) {
        if device_id.is_empty()
            || device_id.len() > 128
            || connection_ref.is_empty()
            || connection_ref.len() > 256
        {
            return;
        }
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        pending.retain(|_, request| {
            request.device != device_id || request.connection_ref != connection_ref
        });
        self.waits.cancel_connection(device_id, connection_ref);
        self.channel_registry.close_connection(
            device_id,
            connection_ref,
            crate::util::now_unix_ms(),
        );
    }

    /// Drop every authenticated channel and its watches. A channel belongs to the
    /// broker connection that carried its handshake, so a replacement
    /// connection must never revive an old observation.
    pub(crate) fn reset_connection(&self) {
        self.fence_connection();
        // The first connection owns no earlier route; a later one is a
        // reconnect for the same Cloud route, so count it once here. `run`
        // calls this exactly once per reconnect, not per failed attempt.
        let route_ready = self
            .cloud_route
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some();
        if route_ready {
            if let Some(metrics) = self.hub_metrics() {
                metrics.record_cloud_reconnect();
            }
        }
    }

    fn fence_connection(&self) {
        // A replacement broker connection must not accept a handshake until
        // Access replays the authoritative revocations for the new connection.
        self.revocation_gate.reset();
        self.set_revocations_pending(true);
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        // Scoped authorities are staged per connection replay. A replacement
        // connection must not inherit permits staged for the old one.
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clear();
        self.waits.cancel_all();
        self.channel_registry.reset();
    }

    /// Reap expired handshakes and channels (and their watches). The MQTT
    /// presence loop calls this so a disconnected Device's watch is released at
    /// channel expiry even when no later handshake arrives to prune it.
    pub(crate) fn prune_expired(&self) {
        self.prune(crate::util::now_unix_ms());
    }

    fn prune(&self, now: i64) {
        let mut pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        pending.retain(|_, entry| entry.expires_at_unix_ms > now);
        drop(pending);
        self.pairing_pending
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, claim| claim.expires_at_unix_ms > now);
        self.completed_pairings
            .lock()
            .unwrap_or_else(|error| error.into_inner())
            .retain(|_, claim| claim.expires_at_unix_ms > now);
        // A staged session authority is a short-lived permit. Reaping it here
        // (the presence loop calls this) prevents an expired session from
        // retaining authority until the process restarts.
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, authority| authority.expires_at_unix_ms > now);
        self.channel_registry.prune(now);
    }

    /// Drop staged authorities for devices whose sessions were revoked.
    fn forget_session_authorities_for(&self, devices: &[String]) {
        if devices.is_empty() {
            return;
        }
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .retain(|_, authority| !devices.iter().any(|device| device == &authority.device_id));
    }

    #[cfg(test)]
    fn session_authority_count(&self) -> usize {
        self.session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .len()
    }

    #[cfg(test)]
    fn channel_count(&self) -> usize {
        self.channel_registry.channel_count()
    }

    #[cfg(test)]
    fn active_watch_ids(&self) -> Vec<String> {
        self.channel_registry.active_watch_ids()
    }

    #[cfg(test)]
    fn has_channel(&self, channel_id: &str) -> bool {
        self.channel_registry.has_channel(channel_id)
    }

    #[cfg(test)]
    fn channel_state_for_test(
        &self,
        channel_id: &str,
    ) -> Option<crate::runtime::channel::ChannelState> {
        self.channel_registry.channel_state(channel_id)
    }

    #[cfg(test)]
    fn close_channel_for_test(&self, channel_id: &str) {
        self.channel_registry.close_channel(channel_id);
    }

    #[cfg(test)]
    fn expire_channel_for_test(&self, channel_id: &str) {
        self.channel_registry
            .expire_channel_for_test(channel_id, crate::util::now_unix_ms());
    }

    fn reply(
        &self,
        request: &HostRequest,
        status: OnlineStatus,
        code: ErrorCode,
        message: &str,
    ) -> HostResult {
        HostResult {
            request_id: request.request_id.clone(),
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            status: status as i32,
            command_id: request.command_id.clone(),
            payload_digest: request.payload_digest.clone(),
            result_body: Vec::new(),
            error_code: code as i32,
            trace_id: request.trace_id.clone(),
            error_message: message.to_string(),
            completed_at_unix_ms: crate::util::now_unix_ms(),
            protocol_version: APPLICATION_PROTOCOL,
            channel_id: request.channel_id.clone(),
            relay_version: relay_version(),
            result_reference: None,
        }
    }

    fn reply_empty(&self, request: &HostRequest, status: OnlineStatus) -> HostResult {
        self.reply(request, status, ErrorCode::Unspecified, "")
    }
}

fn model_selection_payload(result: &serde_json::Value) -> Option<ResponsePayload> {
    let selection: crate::ModelSelectionReceipt =
        serde_json::from_value(result.get("model_selection")?.clone()).ok()?;
    Some(ResponsePayload {
        payload: Some(response_payload::Payload::ModelSelectionReceipt(
            whalerein_proto::ModelSelectionReceipt {
                selected: Some(whalerein_proto::ModelChoice {
                    provider: selection.provider,
                    model: selection.model,
                    effort: selection.effort,
                }),
                effect_scope: selection.effect_scope,
                default_persistence: selection.default_persistence,
            },
        )),
        ..Default::default()
    })
}

fn model_choice(choice: crate::ModelChoice) -> whalerein_proto::ModelChoice {
    whalerein_proto::ModelChoice {
        provider: choice.provider,
        model: choice.model,
        effort: choice.effort,
    }
}

fn model_catalog(catalog: crate::ModelCatalog) -> whalerein_proto::ModelCatalog {
    let complete = catalog.failures.is_empty();
    whalerein_proto::ModelCatalog {
        default_selection: catalog.default_selection.map(model_choice),
        groups: catalog
            .groups
            .into_iter()
            .map(|group| whalerein_proto::ModelProvider {
                id: group.id,
                name: group.name,
                models: group
                    .models
                    .into_iter()
                    .map(|model| whalerein_proto::ModelEntry {
                        id: model.id,
                        name: model.label,
                        efforts: model
                            .efforts
                            .into_iter()
                            .map(|effort| whalerein_proto::ModelEffort {
                                name: effort.clone(),
                                id: effort,
                            })
                            .collect(),
                        default_effort: model.default_effort.unwrap_or_default(),
                    })
                    .collect(),
            })
            .collect(),
        failures: catalog
            .failures
            .into_iter()
            .map(|failure| whalerein_proto::ModelProviderFailure {
                id: failure.id,
                name: failure.name,
                code: ErrorCode::Unavailable as i32,
            })
            .collect(),
        effect_scope: catalog.effect_scope.unwrap_or_else(|| "source".into()),
        complete,
    }
}

/// Opaque pagination cursor: a snapshot digest plus the last emitted session.
/// The digest binds the cursor to the exact ordered inventory it was produced
/// from, so an inventory reorder between pages returns `snapshot_required`
/// instead of silently starting a later page from a shifted position.
fn encode_session_cursor(snapshot: &str, last_session: &str) -> String {
    format!("v1.{snapshot}.{last_session}")
}

fn decode_session_cursor(cursor: &str) -> Option<(String, String)> {
    let rest = cursor.strip_prefix("v1.")?;
    let (snapshot, last) = rest.split_once('.')?;
    if snapshot.len() != 64
        || !snapshot.bytes().all(|byte| byte.is_ascii_hexdigit())
        || last.is_empty()
        || last.contains('.')
    {
        return None;
    }
    Some((snapshot.to_string(), last.to_string()))
}

/// Stable digest of the ordered visible session ids for one instance.
fn session_snapshot_digest(instance_id: &str, sessions: &[crate::VisibleSession]) -> String {
    let mut hasher = sha2::Sha256::new();
    hasher.update(b"whalerein/hub/session-page/v1");
    hasher.update([0u8]);
    hasher.update(instance_id.as_bytes());
    for session in sessions {
        hasher.update([0u8]);
        hasher.update(session.session_id.as_str().as_bytes());
    }
    hex::encode(hasher.finalize())
}

fn proto_session(
    instance_id: &str,
    operations: &[String],
    agent_available: bool,
    session: crate::VisibleSession,
) -> whalerein_proto::SessionSummary {
    let origin = if session.parent_session_id.is_some() {
        "fork"
    } else {
        ""
    };
    whalerein_proto::SessionSummary {
        session_id: session.session_id.as_str().to_string(),
        title: session.title,
        cwd: session.cwd.unwrap_or_default(),
        parent_session_id: session.parent_session_id.unwrap_or_default(),
        origin: origin.into(),
        created_at_unix_ms: 0,
        updated_at_unix_ms: session.updated_at_unix_ms,
        running: session.running,
        agent_available,
        queued_prompts: session.queued_prompts,
        instance_id: instance_id.to_string(),
        source_capabilities: Some(source_capabilities(operations)),
        needs_confirmation: session.needs_confirmation,
        ..Default::default()
    }
}

fn history_change(
    message: crate::HistoryMessage,
    seal: &dyn Fn(&crate::NativeAttachmentRef) -> String,
) -> whalerein_proto::MessageUpsert {
    whalerein_proto::MessageUpsert {
        message: Some(whalerein_proto::ConversationMessage {
            message_id: message.message_id,
            role: role_code(&message.role),
            blocks: history_blocks(message.text, message.blocks, seal),
            authored_at_unix_ms: message.authored_at_unix_ms,
            delivery_id: String::new(),
        }),
        origin: None,
    }
}

fn history_blocks(
    text: String,
    mut blocks: Vec<crate::HistoryBlock>,
    seal: &dyn Fn(&crate::NativeAttachmentRef) -> String,
) -> Vec<whalerein_proto::ContentBlock> {
    use whalerein_proto::content_block::Content;
    if blocks.is_empty() {
        blocks.push(crate::HistoryBlock::Text { text });
    }
    blocks
        .into_iter()
        .enumerate()
        .map(|(index, block)| whalerein_proto::ContentBlock {
            // A settled message uses the same block identity as its native
            // attempt, so clients can reconcile the exact preview prefix.
            block_id: match &block {
                crate::HistoryBlock::Text { .. } => format!("text-{index}"),
                crate::HistoryBlock::Reasoning { .. } => format!("reasoning-{index}"),
                crate::HistoryBlock::ToolActivity(activity) => activity.call_id.clone(),
                crate::HistoryBlock::Notice(_) => "notice".into(),
                crate::HistoryBlock::Attachment(_) => "attachment".into(),
            },
            content: Some(match block {
                crate::HistoryBlock::Text { text } => {
                    Content::Text(whalerein_proto::TextContent { text })
                }
                crate::HistoryBlock::Reasoning { text } => {
                    Content::Reasoning(whalerein_proto::ReasoningContent { text })
                }
                crate::HistoryBlock::ToolActivity(activity) => {
                    Content::ToolActivity(whalerein_proto::ToolActivity {
                        call_id: activity.call_id,
                        stages: activity
                            .stages
                            .into_iter()
                            .map(|stage| stage as i32)
                            .collect(),
                        name: activity.name,
                        summary: activity.summary,
                        result: activity
                            .result
                            .into_iter()
                            .map(|part| whalerein_proto::ToolResultPart {
                                content: Some(match part {
                                    crate::ToolResultPart::Text { text } => {
                                        whalerein_proto::tool_result_part::Content::Text(
                                            whalerein_proto::TextContent { text },
                                        )
                                    }
                                    crate::ToolResultPart::Attachment(attachment) => {
                                        whalerein_proto::tool_result_part::Content::Attachment(
                                            whalerein_proto::AttachmentContent {
                                                media_type: attachment.media_type,
                                                name: attachment.name,
                                                size: attachment.size,
                                                available: attachment.available,
                                                attachment_ref: attachment
                                                    .native
                                                    .as_ref()
                                                    .map(seal)
                                                    .unwrap_or_default(),
                                            },
                                        )
                                    }
                                }),
                            })
                            .collect(),
                        outcome: activity.outcome as i32,
                        progress: activity.progress,
                        failure_code: activity.failure_code,
                    })
                }
                crate::HistoryBlock::Notice(notice) => {
                    Content::Notice(whalerein_proto::NoticeContent {
                        category: notice.category as i32,
                        state: notice.state as i32,
                        summary: notice.summary,
                    })
                }
                crate::HistoryBlock::Attachment(attachment) => {
                    Content::Attachment(whalerein_proto::AttachmentContent {
                        media_type: attachment.media_type,
                        name: attachment.name,
                        size: attachment.size,
                        available: attachment.available,
                        attachment_ref: attachment.native.as_ref().map(seal).unwrap_or_default(),
                    })
                }
            }),
        })
        .collect()
}

fn fit_history_page(page: &mut whalerein_proto::HistoryPage, max_bytes: usize) -> bool {
    let Some(batch) = page.batch.as_mut() else {
        return false;
    };
    if max_bytes == 0 || batch.encoded_len() <= max_bytes {
        return false;
    }
    let mut truncated = false;
    while batch.encoded_len() > max_bytes {
        let Some(change) = batch.changes.last_mut() else {
            break;
        };
        if change.message.is_none() {
            batch.changes.pop();
            continue;
        }
        let message = change.message.as_mut().expect("checked above");
        if message.blocks.len() > 1 {
            message.blocks.pop();
            truncated = true;
        } else if !message.blocks.is_empty() {
            message.blocks.clear();
            truncated = true;
        } else {
            // Dropping this change would lose a committed message. The caller
            // must report the page as too large instead.
            return true;
        }
    }
    if truncated {
        if let Some(change) = batch.changes.last_mut() {
            if let Some(message) = change.message.as_mut() {
                message.blocks.push(whalerein_proto::ContentBlock {
                    block_id: "truncated".into(),
                    content: Some(whalerein_proto::content_block::Content::Text(
                        whalerein_proto::TextContent {
                            text: "Content truncated to the history page budget".into(),
                        },
                    )),
                });
            }
        }
    }
    // The marker itself must fit; without it the client cannot tell that the
    // retained content was bounded, so report the page as too large instead.
    batch.encoded_len() > max_bytes
}

fn event_batch(
    from: Option<&crate::HistoryCursor>,
    messages: Vec<crate::HistoryMessage>,
    to: &crate::HistoryCursor,
    live_epoch: &str,
    seal: &dyn Fn(&crate::NativeAttachmentRef) -> String,
) -> whalerein_proto::HistoryBatch {
    let changes = messages
        .into_iter()
        .map(|mut message| {
            let origin =
                message
                    .origin_attempt
                    .take()
                    .map(|attempt_id| whalerein_proto::AttemptRef {
                        live_epoch: live_epoch.into(),
                        attempt_id,
                    });
            let mut change = history_change(message, seal);
            change.origin = origin;
            change
        })
        .collect();
    whalerein_proto::HistoryBatch {
        from_cursor: from
            .map(|cursor| cursor.0.clone())
            .unwrap_or_else(|| "history-start".into()),
        to_cursor: to.0.clone(),
        batch_id: hex::encode(crate::util::random_bytes(16)),
        changes,
        projection_id: WATCH_PROJECTION.into(),
    }
}

struct WatchContext {
    #[cfg(feature = "test-support")]
    fixture_watch_drops: Arc<watch::FixtureWatchDrops>,
    hub: Arc<Hub>,
    device: DeviceId,
    registry: Arc<ChannelRegistry>,
    outbox: Outbox,
    channel: Arc<SecureChannel>,
    host_id: String,
    device_id: String,
    watch_id: String,
    session: whalerein_proto::SessionKey,
    public_session: PublicSessionId,
    identity: HostIdentity,
    authority: String,
    instance: String,
    /// Staged session authorities shared with the router so a withdrawn
    /// session cannot retain its permit until expiry.
    session_authorities: Arc<Mutex<HashMap<String, whalerein_proto::ScopedAuthority>>>,
}

fn live_frame_parts(update: crate::LiveUpdate) -> (String, whalerein_proto::live_frame::Payload) {
    use whalerein_proto::{
        live_frame::Payload, AttemptEnded, AttemptOutcome, AttemptStarted, BlockKind,
        LiveBlockDelta, LiveBlockReset,
    };
    match update {
        crate::LiveUpdate::Started { .. } => (String::new(), Payload::Started(AttemptStarted {})),
        crate::LiveUpdate::Delta {
            block_id,
            kind,
            text,
        } => {
            let kind = match kind {
                crate::LiveBlockKind::Text => BlockKind::Text,
                crate::LiveBlockKind::Reasoning => BlockKind::Reasoning,
            };
            (
                block_id,
                Payload::Delta(LiveBlockDelta {
                    kind: kind as i32,
                    text,
                }),
            )
        }
        crate::LiveUpdate::Reset {
            block_id,
            kind,
            text,
        } => {
            let kind = match kind {
                crate::LiveBlockKind::Text => BlockKind::Text,
                crate::LiveBlockKind::Reasoning => BlockKind::Reasoning,
            };
            (
                block_id,
                Payload::Reset(LiveBlockReset {
                    kind: kind as i32,
                    text,
                }),
            )
        }
        crate::LiveUpdate::Ended { committed, .. } => (
            String::new(),
            Payload::Ended(AttemptEnded {
                outcome: if committed {
                    AttemptOutcome::Committed as i32
                } else {
                    AttemptOutcome::Abandoned as i32
                },
            }),
        ),
    }
}

fn request_is_expired(expires_at_unix_ms: i64, now_unix_ms: i64) -> bool {
    expires_at_unix_ms != 0 && expires_at_unix_ms <= now_unix_ms
}

/// True when one signed permit is bound to this exact Host process scope.
///
/// `route` is the locally trusted Cloud route: a permit for another workspace,
/// service origin, environment, serving node or route generation is not
/// installed even when its signature is valid.
fn authority_scope_matches(
    host_id: &str,
    authority: &whalerein_proto::ScopedAuthority,
    route: &CloudRoute,
    device_id: &str,
    session_id: &str,
) -> bool {
    const AUTH_VERSION: &str = "whalerein/v1/scoped-authority-v1";
    !route.workspace_id.is_empty()
        && !route.issuer.is_empty()
        && !route.audience.is_empty()
        && !route.node_id.is_empty()
        && route.generation != 0
        && authority.auth_version == AUTH_VERSION
        && authority.host_id == host_id
        && authority.device_id == device_id
        && authority.session_id == session_id
        && !authority.session_id.is_empty()
        && authority.workspace_id == route.workspace_id
        && authority.issuer == route.issuer
        && authority.audience == route.audience
        && authority.environment == route.environment
        && authority.serving_node_id == route.node_id
        && authority.route_generation == route.generation
        && authority.session_proof_public_key.len() == 32
}

fn authority_canonical(authority: &whalerein_proto::ScopedAuthority) -> String {
    format!(
        "whalerein/v1/scoped-authority-v1\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}\n|{}",
        authority.authority_id,
        authority.issuer,
        authority.audience,
        authority.environment,
        authority.workspace_id,
        authority.host_id,
        authority.device_id,
        authority.session_id,
        authority.grant_generation,
        authority.host_grant_generation,
        authority.serving_node_id,
        authority.route_generation,
        base64_url_no_pad(&authority.session_proof_public_key),
        authority.policy_revision,
        authority.issued_at_unix_ms,
        authority.expires_at_unix_ms,
        authority.key_id,
    )
}

fn base64_url_no_pad(bytes: &[u8]) -> String {
    use base64::Engine as _;
    base64::engine::general_purpose::URL_SAFE_NO_PAD.encode(bytes)
}

const LIVE_DELTA_COALESCE_WINDOW: std::time::Duration = std::time::Duration::from_millis(40);
const LIVE_DELTA_MAX_BYTES: usize = 4096;

#[derive(Debug, PartialEq, Eq)]
struct CoalescedLiveDelta {
    attempt: String,
    block_id: String,
    kind: crate::LiveBlockKind,
    first_seq: u64,
    last_seq: u64,
    text: String,
}

#[derive(Default)]
struct LiveDeltaCoalescer {
    pending: Option<CoalescedLiveDelta>,
    last_emit_at: Option<tokio::time::Instant>,
}

impl LiveDeltaCoalescer {
    fn deadline(&self) -> Option<tokio::time::Instant> {
        self.pending.as_ref()?;
        Some(
            self.last_emit_at
                .map(|last| last + LIVE_DELTA_COALESCE_WINDOW)
                .unwrap_or_else(tokio::time::Instant::now),
        )
    }

    fn push(
        &mut self,
        now: tokio::time::Instant,
        attempt: String,
        block_id: String,
        kind: crate::LiveBlockKind,
        seq: u64,
        text: String,
    ) -> Vec<CoalescedLiveDelta> {
        let mut out = Vec::new();
        let same_key = self
            .pending
            .as_ref()
            .is_some_and(|p| p.attempt == attempt && p.block_id == block_id && p.kind == kind);
        if !same_key {
            if let Some(prev) = self.pending.take() {
                self.last_emit_at = Some(now);
                out.push(prev);
            }
        }
        if let Some(pending) = self.pending.as_mut() {
            pending.text.push_str(&text);
            pending.last_seq = seq;
            if pending.text.len() >= LIVE_DELTA_MAX_BYTES {
                if let Some(flushed) = self.pending.take() {
                    self.last_emit_at = Some(now);
                    out.push(flushed);
                }
            }
            return out;
        }
        let within_window = self
            .last_emit_at
            .is_some_and(|last| now.saturating_duration_since(last) < LIVE_DELTA_COALESCE_WINDOW);
        if !within_window || text.len() >= LIVE_DELTA_MAX_BYTES {
            self.last_emit_at = Some(now);
            out.push(CoalescedLiveDelta {
                attempt,
                block_id,
                kind,
                first_seq: seq,
                last_seq: seq,
                text,
            });
        } else {
            self.pending = Some(CoalescedLiveDelta {
                attempt,
                block_id,
                kind,
                first_seq: seq,
                last_seq: seq,
                text,
            });
        }
        out
    }

    fn flush(&mut self, now: tokio::time::Instant) -> Option<CoalescedLiveDelta> {
        let flushed = self.pending.take()?;
        self.last_emit_at = Some(now);
        Some(flushed)
    }
}

async fn run_watch(
    mut events: mpsc::Receiver<crate::RoutedEvent>,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    context: WatchContext,
) {
    let WatchContext {
        #[cfg(feature = "test-support")]
        fixture_watch_drops,
        hub,
        device,
        registry,
        outbox,
        channel,
        host_id,
        device_id,
        watch_id,
        session,
        public_session,
        identity,
        authority,
        instance,
        session_authorities,
    } = context;
    let live_epoch = format!("watch:{watch_id}");
    let mut live_seq = 0u64;
    let mut coalescer = LiveDeltaCoalescer::default();
    let emit = |payload: whalerein_proto::EventPayload, live: bool| {
        let created_at = crate::util::now_unix_ms();
        let aad = crate::transport::crypto::EventAad {
            host_id: &host_id,
            device_id: &device_id,
            channel_id: channel.channel_id(),
            created_at_unix_ms: created_at,
        };
        let Ok(frame) = channel.seal_event(
            &crate::transport::crypto::event_aad(&aad),
            &payload.encode_to_vec(),
        ) else {
            return false;
        };
        let envelope = whalerein_proto::EventEnvelope {
            host_id: host_id.clone(),
            device_id: device_id.clone(),
            channel_id: channel.channel_id().to_string(),
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            created_at_unix_ms: created_at,
            trace_id: String::new(),
            relay_version: relay_version(),
            payload_reference: None,
        };
        let outbound = if live {
            Outbound::Live {
                device_id: device_id.clone(),
                envelope,
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                preview: outbox
                    .preview_trace
                    .as_ref()
                    .and_then(|trace| trace.capture.preview(&payload)),
            }
        } else {
            Outbound::Event {
                device_id: device_id.clone(),
                envelope,
            }
        };
        match outbox.send(outbound) {
            Ok(true) => {
                registry.note_watch_delivery(&watch_id, created_at);
                true
            }
            Ok(false) => true,
            Err(()) => false,
        }
    };
    let emit_coalesced = |delta: CoalescedLiveDelta| {
        let attempt = whalerein_proto::AttemptRef {
            live_epoch: live_epoch.clone(),
            attempt_id: delta.attempt,
        };
        let (block_id, payload) = live_frame_parts(crate::LiveUpdate::Delta {
            block_id: delta.block_id,
            kind: delta.kind,
            text: delta.text,
        });
        let update = whalerein_proto::SessionUpdate {
            watch_id: watch_id.clone(),
            session: Some(session.clone()),
            payload: Some(whalerein_proto::session_update::Payload::Live(
                whalerein_proto::LiveFrame {
                    attempt: Some(attempt),
                    block_id,
                    first_seq: delta.first_seq,
                    last_seq: delta.last_seq,
                    payload: Some(payload),
                },
            )),
        };
        emit(
            whalerein_proto::EventPayload {
                update: Some(update),
                watch_closed: None,
            },
            true,
        )
    };
    loop {
        tokio::select! {
            _ = &mut cancel => return,
            _ = async {
                match coalescer.deadline() {
                    Some(deadline) => tokio::time::sleep_until(deadline).await,
                    None => std::future::pending::<()>().await,
                }
            } => {
                if let Some(delta) = coalescer.flush(tokio::time::Instant::now()) {
                    if !emit_coalesced(delta) {
                        return;
                    }
                }
            }
            event = events.recv() => {
                let is_live_delta = matches!(
                    event,
                    Some(crate::RoutedEvent::Live {
                        update: crate::LiveUpdate::Delta { .. },
                        ..
                    })
                );
                if !is_live_delta {
                    if let Some(delta) = coalescer.flush(tokio::time::Instant::now()) {
                        if !emit_coalesced(delta) {
                            return;
                        }
                    }
                }
                match event {
                    Some(crate::RoutedEvent::HistoryBatch { from, messages, cursor, .. }) => {
                        #[cfg(feature = "test-support")]
                        if messages.iter().any(|message| message.role == "assistant")
                            && fixture_watch_drops.history.consume(&session.session_id) {
                            // Model loss after publishing this cursor. The client
                            // lease must still expose the new head for repair.
                            registry.note_watch_history(&watch_id, cursor.0);
                            continue;
                        }
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::History(
                                event_batch(
                                    from.as_ref(),
                                    messages,
                                    &cursor,
                                    &live_epoch,
                                    &|native| {
                                        crate::transport::attachment_handle::seal(
                                            &identity,
                                            &crate::transport::attachment_handle::AttachmentScope {
                                                host_id: host_id.clone(),
                                                authority: authority.clone(),
                                                instance: instance.clone(),
                                                session: session.session_id.clone(),
                                                device: device_id.clone(),
                                            },
                                            native,
                                            crate::util::now_unix_ms() + attachment_ttl_ms(),
                                        )
                                    },
                                ),
                            )),
                        };
                        if !emit(whalerein_proto::EventPayload {
                            update: Some(update),
                            watch_closed: None,
                        }, false) {
                            return;
                        }
                        registry.note_watch_history(&watch_id, cursor.0);
                    }
                    Some(crate::RoutedEvent::Live { attempt, update, .. }) => {
                        live_seq += 1;
                        #[cfg(feature = "test-support")]
                        if matches!(&update, crate::LiveUpdate::Delta { .. })
                            && fixture_watch_drops.delta.consume(&session.session_id)
                        {
                            continue;
                        }
                        if let crate::LiveUpdate::Delta {
                            block_id,
                            kind,
                            text,
                        } = update
                        {
                            for delta in coalescer.push(
                                tokio::time::Instant::now(),
                                attempt,
                                block_id,
                                kind,
                                live_seq,
                                text,
                            ) {
                                if !emit_coalesced(delta) {
                                    return;
                                }
                            }
                            continue;
                        }
                        let attempt = whalerein_proto::AttemptRef {
                            live_epoch: live_epoch.clone(),
                            attempt_id: attempt,
                        };
                        let (block_id, payload) = live_frame_parts(update);
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::Live(
                                whalerein_proto::LiveFrame {
                                    attempt: Some(attempt),
                                    block_id,
                                    first_seq: live_seq,
                                    last_seq: live_seq,
                                    payload: Some(payload),
                                },
                            )),
                        };
                        if !emit(
                            whalerein_proto::EventPayload {
                                update: Some(update),
                                watch_closed: None,
                            },
                            true,
                        ) {
                            return;
                        }
                    }
                    Some(
                        crate::RoutedEvent::HistoryReset { reason, .. }
                        | crate::RoutedEvent::Gap { reason, .. },
                    ) => {
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::Reset(
                                whalerein_proto::HistoryReset { reason },
                            )),
                        };
                        if !emit(whalerein_proto::EventPayload {
                            update: Some(update),
                            watch_closed: None,
                        }, false) {
                            return;
                        }
                    }
                    Some(crate::RoutedEvent::SessionWithdrawn { .. }) => {
                        // The session ended, so its staged authority is dead
                        // even if its signed expiry has not passed yet.
                        session_authorities
                            .lock()
                            .unwrap_or_else(|poisoned| poisoned.into_inner())
                            .remove(&session.session_id);
                        let _ = emit(whalerein_proto::EventPayload {
                            update: None,
                            watch_closed: Some(whalerein_proto::WatchClosed {
                                watch_id: watch_id.clone(),
                                session: Some(session.clone()),
                                reason: "session_deleted".into(),
                            }),
                        }, false);
                        return;
                    }
                    None => {
                        let _ = emit(whalerein_proto::EventPayload {
                            update: None,
                            watch_closed: Some(whalerein_proto::WatchClosed {
                                watch_id: watch_id.clone(),
                                session: Some(session.clone()),
                                reason: "session_withdrawn".into(),
                            }),
                        }, false);
                        return;
                    }
                    Some(
                        crate::RoutedEvent::QuestionsChanged { .. }
                        | crate::RoutedEvent::QuestionRequested { .. }
                        | crate::RoutedEvent::QuestionResolved { .. },
                    ) => {
                        if registry.watch_question_interest(&watch_id) {
                            let descriptor =
                                question::question_descriptor_for(&hub, &device, &public_session)
                                    .await;
                            let update = whalerein_proto::SessionUpdate {
                                watch_id: watch_id.clone(),
                                session: Some(session.clone()),
                                payload: Some(
                                    whalerein_proto::session_update::Payload::Questions(descriptor),
                                ),
                            };
                            if !emit(
                                whalerein_proto::EventPayload {
                                    update: Some(update),
                                    watch_closed: None,
                                },
                                false,
                            ) {
                                return;
                            }
                        }
                    }
                    Some(_) => {}
                }
            }
        }
    }
}

fn question_batch(
    question: crate::RoutedQuestion,
    stamp: &whalerein_proto::QuestionStamp,
) -> whalerein_proto::QuestionBatch {
    let options = question
        .options
        .into_iter()
        .map(|option| whalerein_proto::QuestionOption {
            label: option.label,
            description: None,
        })
        .collect();
    whalerein_proto::QuestionBatch {
        session_id: question.session.as_str().to_string(),
        batch_id: question.question_id.as_str().to_string(),
        source_epoch: stamp.observation_epoch.clone(),
        version: question.version as u64,
        digest: hex::decode(&question.digest_hex).unwrap_or_default(),
        phase: if question.answered {
            whalerein_proto::QuestionPhase::QuestionSettled as i32
        } else {
            whalerein_proto::QuestionPhase::QuestionOpen as i32
        },
        questions: vec![whalerein_proto::QuestionItem {
            id: question.question_id.as_str().to_string(),
            question: question.prompt,
            detail: None,
            header: None,
            options,
            multi_select: question.answers.is_some_and(|answers| answers > 1),
            intent: None,
        }],
        answerable: !question.answered,
        content_unavailable: false,
    }
}

fn question_stamp(session: &str) -> whalerein_proto::QuestionStamp {
    whalerein_proto::QuestionStamp {
        observation_epoch: format!("questions:{session}"),
        revision: 0,
    }
}

fn proto_approval(approval: crate::RoutedApproval) -> whalerein_proto::Approval {
    let decision = match approval.decision.as_deref() {
        Some("approve") => whalerein_proto::ApprovalDecision::Approve,
        Some("reject") => whalerein_proto::ApprovalDecision::Reject,
        _ => whalerein_proto::ApprovalDecision::Unspecified,
    };
    let state = match approval.decision.as_deref() {
        Some("approve") => whalerein_proto::ApprovalState::Approved,
        Some("reject") => whalerein_proto::ApprovalState::Rejected,
        _ => whalerein_proto::ApprovalState::Pending,
    };
    whalerein_proto::Approval {
        approval_id: approval.approval_id.as_str().to_string(),
        session_id: approval.session.as_str().to_string(),
        tool_name: approval.tool_name,
        call_id: approval.call_id,
        reason: approval.reason,
        digest: hex::decode(&approval.digest_hex).unwrap_or_default(),
        version: approval.version,
        expires_at_unix_ms: approval.expires_at_unix_ms,
        state: state as i32,
        decision: decision as i32,
        instance_id: approval.instance,
        review_availability: whalerein_proto::ApprovalReviewAvailability::ApprovalReviewUnavailable
            as i32,
        ..Default::default()
    }
}

fn role_code(role: &str) -> i32 {
    use whalerein_proto::MessageRole;
    match role {
        "user" => MessageRole::User as i32,
        "assistant" => MessageRole::Assistant as i32,
        "tool" => MessageRole::Tool as i32,
        "notice" => MessageRole::Notice as i32,
        _ => MessageRole::Unspecified as i32,
    }
}

fn map_operation(
    payload: request_payload::Payload,
) -> Result<(OperationKind, OperationTarget, OperationPayload), (ErrorCode, String)> {
    use request_payload::Payload as P;
    let agent = |id: String| {
        if id.is_empty() {
            return Err((ErrorCode::InvalidArgument, "agent_id is required".into()));
        }
        Ok(OperationTarget::Instance(id))
    };
    let session = |id: &str| {
        PublicSessionId::from_hex(id)
            .map(OperationTarget::Session)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))
    };
    match payload {
        P::SendMessage(send) => {
            if send.images.len() > 4 {
                return Err((
                    ErrorCode::InvalidArgument,
                    "at most four images may be attached".into(),
                ));
            }
            let total: usize = send.images.iter().map(|image| image.data.len()).sum();
            if total > 8 * 1024 * 1024
                || send
                    .images
                    .iter()
                    .any(|image| !image.media_type.starts_with("image/") || image.data.is_empty())
            {
                return Err((
                    ErrorCode::InvalidArgument,
                    "invalid image attachment".into(),
                ));
            }
            let target = session(&send.session_id)?;
            let mode = match whalerein_proto::DeliveryMode::try_from(send.delivery_mode) {
                Ok(whalerein_proto::DeliveryMode::StartIfIdle) => crate::DeliveryMode::StartIfIdle,
                Ok(whalerein_proto::DeliveryMode::Steer) => crate::DeliveryMode::Steer,
                Ok(
                    whalerein_proto::DeliveryMode::EnqueueAfterRun
                    | whalerein_proto::DeliveryMode::Unspecified,
                ) => crate::DeliveryMode::EnqueueAfterRun,
                Err(_) => return Err((ErrorCode::InvalidArgument, "invalid delivery mode".into())),
            };
            Ok((
                OperationKind::Send,
                target,
                OperationPayload::Deliver {
                    text: send.text,
                    mode,
                    images: send
                        .images
                        .into_iter()
                        .map(|image| crate::InputImage {
                            media_type: image.media_type,
                            name: image.name,
                            data: image.data,
                        })
                        .collect(),
                },
            ))
        }
        P::Interrupt(interrupt) => Ok((
            OperationKind::Interrupt,
            session(&interrupt.session_id)?,
            OperationPayload::Interrupt { turn: None },
        )),
        P::ResolveApproval(resolve) => {
            let id = PublicApprovalId::from_hex(&resolve.approval_id)
                .map_err(|_| (ErrorCode::InvalidArgument, "invalid approval id".into()))?;
            let decision = match whalerein_proto::ApprovalDecision::try_from(resolve.decision) {
                Ok(whalerein_proto::ApprovalDecision::Approve) => crate::Decision::Approve,
                Ok(whalerein_proto::ApprovalDecision::Reject) => crate::Decision::Reject,
                _ => return Err((ErrorCode::InvalidArgument, "invalid decision".into())),
            };
            Ok((
                OperationKind::Approve,
                OperationTarget::Auto,
                OperationPayload::Approval {
                    public_id: id,
                    decision,
                    digest_hex: hex::encode(resolve.expected_digest),
                    version: resolve.expected_version,
                },
            ))
        }
        P::ReadPendingQueue(read) => Ok((
            OperationKind::QueueList,
            session(&read.session_id)?,
            OperationPayload::QueueList,
        )),
        P::UpdatePendingQueue(update) => {
            let action = whalerein_proto::QueueAction::try_from(update.action)
                .map_err(|_| (ErrorCode::InvalidArgument, "invalid queue action".into()))?;
            match action {
                whalerein_proto::QueueAction::Edit
                | whalerein_proto::QueueAction::Remove
                | whalerein_proto::QueueAction::Promote => {
                    let target = session(&update.session_id)?;
                    let payload = match action {
                        whalerein_proto::QueueAction::Edit => OperationPayload::QueueEdit {
                            item: update.item_id,
                            text: update.text,
                        },
                        whalerein_proto::QueueAction::Remove => OperationPayload::QueueRemove {
                            item: update.item_id,
                        },
                        whalerein_proto::QueueAction::Promote => OperationPayload::QueuePromote {
                            item: update.item_id,
                        },
                        _ => unreachable!(),
                    };
                    let kind = match action {
                        whalerein_proto::QueueAction::Edit => OperationKind::QueueEdit,
                        whalerein_proto::QueueAction::Remove => OperationKind::QueueRemove,
                        whalerein_proto::QueueAction::Promote => OperationKind::QueuePromote,
                        _ => unreachable!(),
                    };
                    Ok((kind, target, payload))
                }
                _ => Err((ErrorCode::InvalidArgument, "invalid queue action".into())),
            }
        }
        P::ReadHistory(read) => {
            let target = session(&read.session_id)?;
            let cursor = if !read.after_cursor.is_empty() {
                Some(crate::HistoryCursor(read.after_cursor))
            } else if !read.continuation.is_empty() {
                Some(crate::HistoryCursor(read.continuation))
            } else {
                read.page
                    .map(|page| page.before_cursor)
                    .filter(|cursor| !cursor.is_empty())
                    .map(crate::HistoryCursor)
            };
            Ok((
                OperationKind::ReadHistory,
                target,
                OperationPayload::ReadHistory {
                    cursor,
                    cut: (!read.cut_cursor.is_empty())
                        .then_some(crate::HistoryCursor(read.cut_cursor)),
                    // An exact read needs a page wide enough to contain the
                    // target; the response is filtered back to one message.
                    limit: if read.exact.is_some() || read.max_messages == 0 {
                        100
                    } else {
                        read.max_messages as usize
                    },
                    exact: read.exact.map(|exact| exact.message_id),
                },
            ))
        }
        P::AnswerQuestion(answer) => {
            let target = session(&answer.session_id)?;
            Ok((
                OperationKind::AnswerQuestion,
                target,
                OperationPayload::BatchQuestion(question::parse_answer(answer)?),
            ))
        }
        P::CancelQuestion(cancel) => {
            let target = session(&cancel.session_id)?;
            Ok((
                OperationKind::AnswerQuestion,
                target,
                OperationPayload::CancelBatchQuestion(question::parse_cancel(cancel)?),
            ))
        }
        P::ListModels(models) => Ok((
            OperationKind::ListModels,
            agent(models.agent_id)?,
            OperationPayload::ListModels,
        )),
        P::SelectSessionModel(select) => {
            let model = if select.provider.is_empty() {
                select.model
            } else {
                format!("{}/{}", select.provider, select.model)
            };
            Ok((
                OperationKind::SetModel,
                session(&select.session_id)?,
                OperationPayload::SetModel {
                    model,
                    effort: select.effort,
                },
            ))
        }
        P::ForkSession(fork) => Ok((
            OperationKind::Fork,
            session(&fork.session_id)?,
            OperationPayload::Fork { from_turn: None },
        )),
        P::CreateSession(create) => {
            let target = agent(create.agent_id)?;
            Ok((
                OperationKind::CreateSession,
                target,
                OperationPayload::Create {
                    preferred_session: create
                        .preferred_session_id
                        .as_deref()
                        .map(PublicSessionId::from_hex)
                        .transpose()
                        .map_err(|_| {
                            (
                                ErrorCode::InvalidArgument,
                                "invalid preferred session id".into(),
                            )
                        })?,
                    cwd: create.cwd,
                    workspace: create.workspace_id,
                    preset: create.agent_preset,
                },
            ))
        }
        _ => Err((
            ErrorCode::UnsupportedCapability,
            "operation is not served by this Host".into(),
        )),
    }
}

/// Metric kind for a query served directly by the router rather than through
/// [`HostRouter::operation`]. Routed operations return `None` here so they are
/// counted exactly once, next to their durable receipt.
fn direct_operation_kind(payload: &RequestPayload) -> Option<OperationKind> {
    use request_payload::Payload as P;
    match payload.payload.as_ref()? {
        P::ListSources(_) => Some(OperationKind::ListInstances),
        P::ListSessions(_) => Some(OperationKind::ListSessions),
        P::GetRuntimeSnapshot(_) | P::GetSession(_) | P::CheckVersions(_) => {
            Some(OperationKind::ReadState)
        }
        P::GetCommandResult(_) => Some(OperationKind::ReadState),
        P::ReadSessionModel(_) => Some(OperationKind::ReadModel),
        P::ReadMessageReply(_) => Some(OperationKind::ReadMessageReply),
        P::WatchSession(_) | P::UnwatchSession(_) => Some(OperationKind::Watch),
        P::WaitSession(_) => Some(OperationKind::Wait),
        P::ReadWaitState(_) => Some(OperationKind::ReadState),
        P::ListApprovals(_) | P::GetApproval(_) => Some(OperationKind::Approve),
        P::ListQuestions(_)
        | P::GetQuestion(_)
        | P::CancelQuestionAnswer(_)
        | P::CancelQuestion(_) => Some(OperationKind::AnswerQuestion),
        P::OpenAttachment(_) => Some(OperationKind::AttachmentOpen),
        _ => None,
    }
}

/// Map a typed error to the operation outcome it represents. A denial and a
/// stale/busy conflict must still be counted.
fn outcome_for_error_code(code: ErrorCode) -> OperationOutcome {
    match code {
        ErrorCode::Forbidden | ErrorCode::Unauthorized => OperationOutcome::Denied,
        ErrorCode::Unavailable => OperationOutcome::Unknown,
        ErrorCode::Internal | ErrorCode::Unspecified => OperationOutcome::Failed,
        _ => OperationOutcome::Rejected,
    }
}

/// Map the durable receipt state to one terminal outcome.
fn outcome_for_receipt_state(state: ReceiptState) -> OperationOutcome {
    match state {
        ReceiptState::Confirmed => OperationOutcome::Confirmed,
        ReceiptState::Rejected => OperationOutcome::Rejected,
        ReceiptState::Denied => OperationOutcome::Denied,
        ReceiptState::FailedBeforeDispatch => OperationOutcome::Failed,
        ReceiptState::Admitted | ReceiptState::Unknown => OperationOutcome::Unknown,
    }
}

fn channel_error(error: RegistryError) -> (ErrorCode, String) {
    match error {
        RegistryError::UnknownChannel => {
            (ErrorCode::Unauthorized, "channel is not installed".into())
        }
        RegistryError::DeviceMismatch => (ErrorCode::Forbidden, "channel device mismatch".into()),
        RegistryError::MissingGrant => (ErrorCode::Unauthorized, "channel has no grant".into()),
        RegistryError::ChannelConflict => (ErrorCode::Conflict, "channel already installed".into()),
        RegistryError::ConnectionClosed => {
            (ErrorCode::Unavailable, "broker connection closed".into())
        }
    }
}

fn parse_session(id: String) -> Result<crate::PublicSessionId, (ErrorCode, String)> {
    crate::PublicSessionId::from_hex(id)
        .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))
}

fn hub_error(error: HubError) -> (ErrorCode, String) {
    match error {
        HubError::Unauthorized => (ErrorCode::Unauthorized, "device unauthorized".into()),
        HubError::SourceUnauthorized => (ErrorCode::Unauthorized, error.to_string()),
        HubError::SourceResponseTooLarge => (ErrorCode::PayloadTooLarge, error.to_string()),
        HubError::RecoveryRequired => (
            ErrorCode::Unauthorized,
            "device key changed; pair again".into(),
        ),
        HubError::Revoked => (ErrorCode::Forbidden, "device grant revoked".into()),
        HubError::RightDenied => (ErrorCode::Forbidden, "right denied".into()),
        HubError::NotChecked => (ErrorCode::Forbidden, "instance not checked".into()),
        HubError::ScopeDenied => (ErrorCode::Forbidden, "scope denied".into()),
        HubError::SelectionRequired => (ErrorCode::SelectionRequired, "selection required".into()),
        HubError::InstanceUnavailable => (
            ErrorCode::InstanceUnavailable,
            "instance unavailable".into(),
        ),
        HubError::InstanceNotFound => (ErrorCode::NotFound, "Agent not found".into()),
        HubError::AgentConflict => (
            ErrorCode::Conflict,
            "Agent has conflicting live processes".into(),
        ),
        HubError::Offline | HubError::IdentityUnstable => {
            (ErrorCode::Unavailable, "Agent unavailable".into())
        }
        HubError::InvalidRequest(detail) => (ErrorCode::InvalidArgument, detail),
        HubError::SessionNotFound => (ErrorCode::NotFound, "session not found".into()),
        HubError::ApprovalNotFound => (ErrorCode::NotFound, "approval not found".into()),
        HubError::QuestionNotFound => (ErrorCode::NotFound, "question not found".into()),
        HubError::ApprovalGuardMismatch => (ErrorCode::Conflict, "approval guard mismatch".into()),
        HubError::StaleTarget => (ErrorCode::Conflict, "stale target".into()),
        HubError::OperationConflict(_) => (
            ErrorCode::PayloadDigestMismatch,
            "operation id was reused with a different payload".into(),
        ),
        HubError::Expired => (ErrorCode::Expired, "expired".into()),
        HubError::Unsupported => (ErrorCode::UnsupportedCapability, "unsupported".into()),
        HubError::Busy => (ErrorCode::Conflict, "busy".into()),
        other => (ErrorCode::Internal, other.to_string()),
    }
}

fn error_code_for(detail: Option<&str>) -> ErrorCode {
    match detail {
        Some("selection_required") => ErrorCode::SelectionRequired,
        Some("instance_unavailable") => ErrorCode::InstanceUnavailable,
        Some("instance_offline") => ErrorCode::Unavailable,
        Some("agent_conflict") => ErrorCode::Conflict,
        Some("conflict") => ErrorCode::Conflict,
        Some("invalid_request") => ErrorCode::InvalidArgument,
        Some("payload_too_large") => ErrorCode::PayloadTooLarge,
        Some("capability_missing" | "unsupported") => ErrorCode::UnsupportedCapability,
        Some("instance_not_checked") | Some("scope_denied") | Some("right_denied") => {
            ErrorCode::Forbidden
        }
        // A command whose grant was revoked is an authorization outcome: the
        // Device must re-authenticate, not retry an internal failure.
        Some("grant_revoked") => ErrorCode::Forbidden,
        Some("protocol_mismatch") => ErrorCode::ProtocolVersionIncompatible,
        Some("approval_guard_mismatch") => ErrorCode::ApprovalVersionMismatch,
        // A second decision on a question is a state conflict, not an internal
        // failure. Approval resolves use the dedicated code above instead.
        Some("already_decided") | Some("already_answered") => ErrorCode::Conflict,
        Some("approval_expired") => ErrorCode::ApprovalExpired,
        Some("approval_already_resolved") => ErrorCode::ApprovalAlreadyResolved,
        Some("approval_unavailable") => ErrorCode::ApprovalUnavailable,
        Some("approval_not_found")
        | Some("question_not_found")
        | Some("session_not_found")
        | Some("instance_not_found")
        | Some("not_found") => ErrorCode::NotFound,
        Some("stale_target") | Some("target_changed_before_dispatch") => ErrorCode::Conflict,
        Some("expired") => ErrorCode::Expired,
        _ => ErrorCode::Internal,
    }
}

fn source_capabilities(operations: &[String]) -> whalerein_proto::SourceCapabilities {
    let has = |name: &str| operations.iter().any(|operation| operation == name);
    whalerein_proto::SourceCapabilities {
        history: has("read_history"),
        resumable_history: has("read_history"),
        live_text: has("live_text"),
        interrupt: has("interrupt"),
        approvals: has("approve"),
        delivery_modes: if !has("send") {
            Vec::new()
        } else if has("queue_list") {
            vec![
                whalerein_proto::DeliveryMode::StartIfIdle as i32,
                whalerein_proto::DeliveryMode::EnqueueAfterRun as i32,
                whalerein_proto::DeliveryMode::Steer as i32,
            ]
        } else {
            vec![whalerein_proto::DeliveryMode::StartIfIdle as i32]
        },
        live_reasoning: has("live_reasoning"),
        tool_activity: has("tool_activity"),
        conversation_notices: has("conversation_notices"),
        attachments: has("attachment_open"),
        model_selection: has("set_model"),
        pending_queue_read: has("queue_list"),
        pending_queue_edit: has("queue_edit"),
        pending_queue_remove: has("queue_remove"),
        pending_queue_steer: has("queue_promote"),
        session_fork: has("fork"),
        ..Default::default()
    }
}

fn host_capabilities() -> whalerein_proto::CapabilitySet {
    use whalerein_proto::Capability;
    whalerein_proto::CapabilitySet {
        capabilities: vec![
            Capability::Sessions as i32,
            Capability::Events as i32,
            Capability::Messages as i32,
            Capability::Approvals as i32,
            Capability::Interrupt as i32,
            Capability::Sync as i32,
            Capability::Snapshot as i32,
        ],
        protocol_version: APPLICATION_PROTOCOL,
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod cloud_route_tests {
    use super::*;

    #[tokio::test]
    async fn a_cloud_route_produces_a_scoped_attach_proof() {
        let dir = tempfile::tempdir().expect("temp dir");
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path())).expect("open hub");
        let identity = crate::transport::crypto::HostIdentity::generate();
        let router = HostRouter::new(Arc::clone(&hub), "host-1", identity);
        let mut unconfigured = whalerein_proto::HostReady::default();
        router.sign_readiness(&mut unconfigured);
        assert!(unconfigured.route_signature.is_empty());
        hub.set_authority(
            crate::AuthorityId::cloud("acct", "ws-1").unwrap(),
            ServiceMode::Cloud,
        )
        .unwrap();
        router.set_cloud_route(CloudRoute {
            service: "service".into(),
            environment: "local".into(),
            node_id: "node-1".into(),
            incarnation: "inc-1".into(),
            generation: 3,
            workspace_id: "ws-1".into(),
            issuer: "https://cloud.example".into(),
            audience: "https://access.example".into(),
        });
        use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
        let mut ready = whalerein_proto::HostReady {
            display_name: "Studio | Mac".into(),
            ..Default::default()
        };
        router.sign_readiness(&mut ready);
        assert_eq!(ready.route_generation, 3);
        assert_eq!(ready.route_service, "service");
        assert_eq!(ready.route_environment, "local");
        assert_eq!(ready.route_challenge.len(), 32);
        assert!(ready.route_signed_at_unix_ms > 0);
        let canonical = format!(
            "whalerein/v1/host-route|attach|service|local|host-1|node-1|inc-1|{}|3|{}|{}|{}|U3R1ZGlvIHwgTWFj|0|0|{}",
            ready.route_challenge,
            URL_SAFE_NO_PAD.encode(&ready.identity_pq_public_key),
            ready.route_signed_at_unix_ms,
            URL_SAFE_NO_PAD.encode(&ready.authority_id),
            ready.summary_at_unix_ms,
        );
        assert_eq!(ready.authority_id.len(), 64);
        assert!(!ready.authority_id.contains("acct"));
        let key =
            whalerein_crypto::HybridPublicKey::try_from(router.identity.public_key().as_slice())
                .unwrap();
        let signature = whalerein_crypto::HybridSignature::try_from(
            [ready.route_signature, ready.route_pq_signature]
                .concat()
                .as_slice(),
        )
        .unwrap();
        key.verify(canonical.as_bytes(), &signature).unwrap();
        assert!(key
            .verify(canonical.replace("|0|0|", "|2|0|").as_bytes(), &signature)
            .is_err());
    }
}

#[cfg(test)]
mod authority_canonical_tests {
    use super::authority_canonical;

    #[test]
    fn authority_canonical_matches_central_domain_separated_bytes() {
        let authority = whalerein_proto::ScopedAuthority {
            authority_id: "auth-1".into(),
            issuer: "issuer".into(),
            audience: "audience".into(),
            environment: "local".into(),
            workspace_id: "ws-1".into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            session_id: "session-1".into(),
            grant_generation: 2,
            host_grant_generation: 3,
            serving_node_id: "node-1".into(),
            route_generation: 4,
            session_proof_public_key: vec![1, 2, 3],
            policy_revision: "5".into(),
            issued_at_unix_ms: 10,
            expires_at_unix_ms: 20,
            key_id: "key-1".into(),
            signature: Vec::new(),
            auth_version: "whalerein/v1/scoped-authority-v1".into(),
        };
        assert_eq!(
            authority_canonical(&authority),
            "whalerein/v1/scoped-authority-v1\n|auth-1\n|issuer\n|audience\n|local\n|ws-1\n|host-1\n|device-1\n|session-1\n|2\n|3\n|node-1\n|4\n|AQID\n|5\n|10\n|20\n|key-1"
        );
    }

    #[test]
    fn live_delta_coalescer_emits_leading_token_immediately_and_coalesces_window() {
        use crate::transport::router::{
            LiveDeltaCoalescer, LIVE_DELTA_COALESCE_WINDOW, LIVE_DELTA_MAX_BYTES,
        };
        let mut coalescer = LiveDeltaCoalescer::default();
        let t0 = tokio::time::Instant::now();

        // First token emits immediately (0ms TTFT).
        let first = coalescer.push(
            t0,
            "a1".into(),
            "b1".into(),
            crate::LiveBlockKind::Text,
            1,
            "Hello".into(),
        );
        assert_eq!(first.len(), 1);
        assert_eq!(first[0].first_seq, 1);
        assert_eq!(first[0].last_seq, 1);
        assert_eq!(first[0].text, "Hello");
        assert!(coalescer.deadline().is_none());

        // Subsequent tokens within the 40ms window coalesce into one pending range.
        assert!(coalescer
            .push(
                t0 + std::time::Duration::from_millis(5),
                "a1".into(),
                "b1".into(),
                crate::LiveBlockKind::Text,
                2,
                " ".into(),
            )
            .is_empty());
        assert!(coalescer
            .push(
                t0 + std::time::Duration::from_millis(12),
                "a1".into(),
                "b1".into(),
                crate::LiveBlockKind::Text,
                3,
                "world".into(),
            )
            .is_empty());
        assert_eq!(coalescer.deadline(), Some(t0 + LIVE_DELTA_COALESCE_WINDOW));

        // Switching block/kind flushes the previous pending batch before accepting the new one.
        let switched = coalescer.push(
            t0 + std::time::Duration::from_millis(20),
            "a1".into(),
            "b2".into(),
            crate::LiveBlockKind::Reasoning,
            4,
            "think".into(),
        );
        assert_eq!(switched.len(), 1);
        assert_eq!(switched[0].first_seq, 2);
        assert_eq!(switched[0].last_seq, 3);
        assert_eq!(switched[0].text, " world");

        // Explicit flush drains the remaining buffered block.
        let flushed = coalescer
            .flush(t0 + std::time::Duration::from_millis(60))
            .unwrap();
        assert_eq!(flushed.block_id, "b2");
        assert_eq!(flushed.first_seq, 4);
        assert_eq!(flushed.last_seq, 4);
        assert_eq!(flushed.text, "think");

        // Reaching LIVE_DELTA_MAX_BYTES flushes immediately without waiting for the timer.
        let big = "x".repeat(LIVE_DELTA_MAX_BYTES);
        let emitted = coalescer.push(
            t0 + std::time::Duration::from_millis(65),
            "a1".into(),
            "b2".into(),
            crate::LiveBlockKind::Reasoning,
            5,
            big.clone(),
        );
        assert_eq!(emitted.len(), 1);
        assert_eq!(emitted[0].text.len(), LIVE_DELTA_MAX_BYTES);
        assert!(coalescer.deadline().is_none());
    }
}
