//! Host request router for the relay wire.
//!
//! The router owns Noise channel state, opens encrypted query/command frames,
//! dispatches into the Hub service and seals the response. It is independent of
//! the MQTT client so the same logic is exercised by in-process tests.
//!
//! Attachment environment contract (all optional):
//!
//! * `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS`: object/cache lifetime, default 12 h.
//! * `WHALEREIN_ATTACHMENT_MIN_REMAINING_MS`: cache-hit safety margin, default
//!   5 min; a hit with less lifetime left is re-materialized.
//! * `WHALEREIN_ATTACHMENT_MAX_BYTES`: local admission limit, default 32 MiB.
//! * `WHALEREIN_ATTACHMENT_VERIFY_TTL_MS` / `..._NEGATIVE_TTL_MS`: verify result
//!   cache lifetimes, default 30 s / 15 s.
//! * `WHALEREIN_ATTACHMENT_VERIFY_CACHE_ENTRIES`: bounded verify cache, 4096.
//! * `WHALEREIN_HUB_ATTACHMENT_CONCURRENCY`: request/upload task limit, 8.
//!   unless set.

mod owner;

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
    request_payload, response_payload, ChannelHello, ChannelReady, EncryptedFrame, ErrorCode,
    HostRequest, HostResult, ListSessions, OnlineStatus, PairingFinish, Ping, Pong, RequestKind,
    RequestPayload, ResponsePayload, SessionList, SourceAvailability, SourceCatalog,
    SourceInstance,
};

use super::access::{AccessError, VerifyOutcome};
use super::attachment_metrics::{AttachmentMetrics, UploadFailureReason};
use super::crypto::{
    channel_prologue, request_aad, CryptoError, HostIdentity, RequestAad, SecureChannel,
};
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
/// Sealed results above this size are uploaded and referenced.
const RESULT_INLINE_LIMIT: usize = 32 * 1024;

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
    },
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
/// Access retention defaults to 24 hours, so a 12-hour object lifetime keeps a
/// two-times margin instead of producing a fresh Access row and COS object
/// every 15 minutes. `WHALEREIN_ATTACHMENT_OBJECT_TTL_MS` overrides it.
const ATTACHMENT_OBJECT_TTL_MS: i64 = 12 * 60 * 60 * 1000;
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
/// Local admission limit before any spool file is created.
const ATTACHMENT_MAX_BYTES: u64 = 32 * 1024 * 1024;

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
    let session_id = result
        .get("session_id")
        .and_then(|value| value.as_str())
        .filter(|value| !value.is_empty())?
        .to_string();
    let parent_session_id = result
        .get("parent_session_id")
        .and_then(|value| value.as_str())
        .unwrap_or_default()
        .to_string();
    Some(
        ResponsePayload {
            payload: Some(response_payload::Payload::LifecycleReceipt(
                whalerein_proto::LifecycleReceipt {
                    session_id,
                    operation: operation.into(),
                    disposition: whalerein_proto::LifecycleDisposition::Ready as i32,
                    phase: "COMPLETE".into(),
                    parent_session_id,
                    operation_id: row.operation_id.clone(),
                    ..Default::default()
                },
            )),
            ..Default::default()
        }
        .encode_to_vec(),
    )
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
    outbox: Mutex<Option<mpsc::UnboundedSender<Outbound>>>,
    access: Arc<Mutex<Option<crate::transport::access::AccessClient>>>,
    attachment_flights: Mutex<HashMap<String, Arc<AttachmentFlight>>>,
    spool_dir: std::path::PathBuf,
    attachment_ttl_ms: i64,
    attachment_min_remaining_ms: i64,
    attachment_max_bytes: AtomicU64,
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
            channel_authority: Mutex::new(channel_authority),
            diagnostics: Mutex::new(None),
            hub_metrics: Mutex::new(None),
            authority_public_key: Mutex::new(None),
            session_authorities: Arc::new(Mutex::new(HashMap::new())),
            cloud_route: Mutex::new(None),
            route_challenge: crate::util::random_hex(16),
            outbox: Mutex::new(None),
            access: Arc::new(Mutex::new(None)),
            attachment_flights: Mutex::new(HashMap::new()),
            spool_dir,
            attachment_ttl_ms,
            attachment_min_remaining_ms: attachment_min_remaining_ms(attachment_ttl_ms),
            attachment_max_bytes: AtomicU64::new(attachment_max_bytes()),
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
            .unwrap_or_else(|poisoned| poisoned.into_inner());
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

    /// Attach the transport publisher. Called once before the broker loop.
    pub fn set_outbox(&self, outbox: mpsc::UnboundedSender<Outbound>) {
        *self
            .outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(outbox);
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

    fn outbox(&self) -> Option<mpsc::UnboundedSender<Outbound>> {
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
        self.sync_channel_authority();
        self.ensure_maintenance();
        if request.request_id.is_empty() || request.request_id.len() > 128 {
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
            RequestKind::Query | RequestKind::Command => Some(self.encrypted(request).await),
            RequestKind::HostClients => Some(self.reply_empty(&request, OnlineStatus::Succeeded)),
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

    async fn pairing(&self, request: HostRequest) -> HostResult {
        use whalerein_proto::{
            PairingClaim, PairingClaimResult, PairingClaimStatus, PairingHello, PairingHelloReply,
            PairingPhase,
        };
        if self.revocations_pending() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::RevocationsPending,
                "revocation replay pending",
            );
        }
        let claim = match PairingClaim::decode(request.body.as_slice()) {
            Ok(claim) => claim,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "pairing claim invalid",
                )
            }
        };
        let phase = PairingPhase::try_from(claim.phase).unwrap_or(PairingPhase::Unspecified);
        let now = crate::util::now_unix_ms();
        if claim.expires_at_unix_ms != 0 && claim.expires_at_unix_ms < now {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "pairing claim expired",
            );
        }
        let token_required = matches!(phase, PairingPhase::Hello | PairingPhase::Finish);
        if claim.claim_id.is_empty()
            || claim.device_id.is_empty()
            || (token_required && claim.token_hash.is_empty())
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "pairing claim incomplete",
            );
        }
        if let Some(result) = self.standalone_pairing(&request, &claim, phase, now) {
            return result;
        }
        // COMMIT is the only phase that names the grant generation Access is
        // activating. Earlier phases carry no generation and create no grant,
        // and Access has already fenced its own revoked devices there.
        if matches!(phase, PairingPhase::Commit) {
            if let Ok(device) = DeviceId::parse(claim.device_id.clone()) {
                if self.device_revoked(&device, claim.grant_generation) {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "device revoked",
                    );
                }
            }
        }
        match phase {
            PairingPhase::Hello => {
                if self
                    .pairing_pending
                    .lock()
                    .unwrap_or_else(|error| error.into_inner())
                    .len()
                    >= MAX_PENDING_HANDSHAKES
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::RateLimited,
                        "too many pending handshakes",
                    );
                }
                if claim.noise_message.is_empty() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "pairing hello missing",
                    );
                }
                let prologue = crate::transport::crypto::pairing_prologue(
                    &self.host_id,
                    &claim.token_hash,
                    &claim.claim_id,
                );
                let incoming = match IncomingHello::parse(&prologue, &claim.noise_message) {
                    Ok(incoming) => incoming,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing hello rejected",
                        )
                    }
                };
                let hello = match PairingHello::decode(incoming.payload()) {
                    Ok(hello) => hello,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::InvalidArgument,
                            "pairing hello invalid",
                        )
                    }
                };
                if hello.device_id != claim.device_id
                    || hello.host_id != self.host_id
                    || hello.protocol_version != APPLICATION_PROTOCOL
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing identity mismatch",
                    );
                }
                let reply = PairingHelloReply {
                    host_id: self.host_id.clone(),
                    device_id: claim.device_id.clone(),
                    protocol_version: APPLICATION_PROTOCOL,
                    capabilities: Some(host_capabilities()),
                    host_nonce: hex::encode(crate::util::random_bytes(16)),
                };
                let (handshake, message) =
                    match incoming.respond(self.identity.signing(), &reply.encode_to_vec()) {
                        Ok(response) => response,
                        Err(_) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::Internal,
                                "pairing reply failed",
                            )
                        }
                    };
                self.pairing_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        claim.claim_id.clone(),
                        PairingPending {
                            device: claim.device_id.clone(),
                            device_public_key: claim_public_key(&claim),
                            handshake,
                            display_name: hello.display_name,
                            platform: hello.os,
                            token_hash: claim.token_hash.clone(),
                            expires_at_unix_ms: if claim.expires_at_unix_ms == 0 {
                                now + 120_000
                            } else {
                                claim.expires_at_unix_ms
                            },
                        },
                    );
                let result = PairingClaimResult {
                    noise_message: message,
                    host_public_key: self.identity.authorization_public_key().to_vec(),
                    host_pq_public_key: self.identity.pq_public_key().to_vec(),
                    host_fingerprint: self.fingerprint(),
                    device_id: claim.device_id,
                    device_public_key: claim.device_public_key,
                    device_pq_public_key: claim.device_pq_public_key,
                    authorized: false,
                    device_auth_hash: Vec::new(),
                    grant_id: String::new(),
                    status: PairingClaimStatus::Unspecified as i32,
                };
                let mut result_host = self.reply_empty(&request, OnlineStatus::Succeeded);
                result_host.result_body = result.encode_to_vec();
                result_host
            }
            PairingPhase::Finish => {
                if claim.noise_message.is_empty() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "pairing finish missing",
                    );
                }
                let pending = self
                    .pairing_pending
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .remove(&claim.claim_id);
                let Some(pending) = pending else {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing claim is not pending",
                    );
                };
                if pending.device != claim.device_id
                    || pending.token_hash != claim.token_hash
                    || (pending.expires_at_unix_ms != 0 && pending.expires_at_unix_ms < now)
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing claim changed",
                    );
                }
                let (session, payload) = match pending.handshake.finish(&claim.noise_message) {
                    Ok(finish) => finish,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing finish rejected",
                        )
                    }
                };
                let finish = match PairingFinish::decode(payload.as_slice()) {
                    Ok(finish) => finish,
                    Err(_) => {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::InvalidArgument,
                            "pairing finish invalid",
                        )
                    }
                };
                if finish.device_id != claim.device_id || finish.host_id != self.host_id {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing identity mismatch",
                    );
                }
                if finish.host_fingerprint != self.fingerprint() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "host fingerprint not confirmed",
                    );
                }
                if claim.device_auth_hash.len() != 32
                    || claim.device_auth_hash.as_slice() != finish.device_auth_hash.as_slice()
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing credential binding mismatch",
                    );
                }
                let remote = session.peer.as_bytes();
                if !pending.device_public_key.is_empty()
                    && remote.as_slice() != pending.device_public_key.as_slice()
                {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Forbidden,
                        "pairing key mismatch",
                    );
                }
                if DeviceId::parse(claim.device_id.clone()).is_err() {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::InvalidArgument,
                        "device id invalid",
                    );
                }
                if let Some(binding) = self
                    .hub
                    .authority()
                    .filter(|binding| binding.mode == ServiceMode::Standalone)
                {
                    use crate::store::presence::{device_metadata, StandaloneClaim};
                    if claim.device_auth_hash.len() != 32 {
                        return self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Unauthorized,
                            "pairing credential binding required",
                        );
                    }
                    let store = self.hub.store();
                    match store
                        .active_grant_for_device(binding.authority.as_str(), &claim.device_id)
                    {
                        Ok(None) => {}
                        Ok(Some(_)) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::PairingFenced,
                                "an active grant already authorizes this device",
                            );
                        }
                        Err(_) => {
                            return self.reply(
                                &request,
                                OnlineStatus::Rejected,
                                ErrorCode::Internal,
                                "pairing unavailable",
                            );
                        }
                    }
                    let (display_name, platform) =
                        device_metadata(&claim.device_id, &pending.display_name, &pending.platform);
                    let intent = StandaloneClaim {
                        claim_id: claim.claim_id.clone(),
                        device_id: claim.device_id.clone(),
                        public_key: remote.to_vec(),
                        auth_hash: finish.device_auth_hash,
                        finish_hash: sha256_bytes(&claim.noise_message).to_vec(),
                        token_hash: pending.token_hash,
                        display_name,
                        platform,
                        expires_at: if claim.expires_at_unix_ms > 0 {
                            claim.expires_at_unix_ms.min(pending.expires_at_unix_ms)
                        } else {
                            pending.expires_at_unix_ms
                        },
                        status: PairingClaimStatus::PendingApproval,
                        grant_id: String::new(),
                        grant_generation: 0,
                    };
                    return match store.stage_standalone_claim(binding.authority.as_str(), &intent) {
                        Ok(true) => {
                            self.standalone_pairing_response(&request, &intent, intent.status)
                        }
                        Ok(false) => self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::PairingFenced,
                            "pairing invitation already claimed",
                        ),
                        Err(_) => self.reply(
                            &request,
                            OnlineStatus::Rejected,
                            ErrorCode::Internal,
                            "pairing unavailable",
                        ),
                    };
                }
                self.completed_pairings
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .insert(
                        claim.claim_id.clone(),
                        CompletedPairing {
                            device: claim.device_id.clone(),
                            device_public_key: remote.to_vec(),
                            device_auth_hash: finish.device_auth_hash.clone(),
                            display_name: pending.display_name,
                            platform: pending.platform,
                            token_hash: pending.token_hash,
                            expires_at_unix_ms: if claim.expires_at_unix_ms == 0 {
                                now + 120_000
                            } else {
                                claim.expires_at_unix_ms
                            },
                        },
                    );
                let result = PairingClaimResult {
                    noise_message: Vec::new(),
                    host_public_key: self.identity.authorization_public_key().to_vec(),
                    host_pq_public_key: self.identity.pq_public_key().to_vec(),
                    host_fingerprint: self.fingerprint(),
                    device_id: claim.device_id,
                    device_public_key: session.peer.ed25519().to_vec(),
                    device_pq_public_key: session.peer.ml_dsa65().to_vec(),
                    authorized: false,
                    device_auth_hash: finish.device_auth_hash,
                    grant_id: String::new(),
                    status: PairingClaimStatus::Unspecified as i32,
                };
                let mut result_host = self.reply_empty(&request, OnlineStatus::Succeeded);
                result_host.result_body = result.encode_to_vec();
                result_host
            }
            PairingPhase::Authorize => self.pairing_authorize(&request, &claim, now),
            PairingPhase::Commit => self.pairing_commit(&request, &claim, now),
            _ => self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::UnsupportedCapability,
                "pairing phase is not served here",
            ),
        }
    }

    fn pairing_authorize(
        &self,
        request: &HostRequest,
        claim: &whalerein_proto::PairingClaim,
        now: i64,
    ) -> HostResult {
        let completed = self
            .completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&claim.claim_id)
            .map(|completed| CompletedPairing {
                device: completed.device.clone(),
                device_public_key: completed.device_public_key.clone(),
                device_auth_hash: completed.device_auth_hash.clone(),
                display_name: completed.display_name.clone(),
                platform: completed.platform.clone(),
                token_hash: completed.token_hash.clone(),
                expires_at_unix_ms: completed.expires_at_unix_ms,
            });
        let Some(completed) = completed else {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing not finished",
            );
        };
        if completed.device != claim.device_id
            || (!claim.token_hash.is_empty() && completed.token_hash != claim.token_hash)
            || (completed.expires_at_unix_ms != 0 && completed.expires_at_unix_ms < now)
            || claim_public_key(claim) != completed.device_public_key
        {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing candidate mismatch",
            );
        }
        let result = whalerein_proto::PairingClaimResult {
            device_id: completed.device,
            device_public_key: completed.device_public_key[..32].to_vec(),
            device_pq_public_key: completed.device_public_key[32..].to_vec(),
            authorized: true,
            ..Default::default()
        };
        let mut host = self.reply_empty(request, OnlineStatus::Succeeded);
        host.result_body = result.encode_to_vec();
        host
    }

    fn pairing_commit(
        &self,
        request: &HostRequest,
        claim: &whalerein_proto::PairingClaim,
        now: i64,
    ) -> HostResult {
        let completed = self
            .completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&claim.claim_id)
            .map(|completed| CompletedPairing {
                device: completed.device.clone(),
                device_public_key: completed.device_public_key.clone(),
                device_auth_hash: completed.device_auth_hash.clone(),
                display_name: completed.display_name.clone(),
                platform: completed.platform.clone(),
                token_hash: completed.token_hash.clone(),
                expires_at_unix_ms: completed.expires_at_unix_ms,
            });
        let Some(completed) = completed else {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing not finished",
            );
        };
        if completed.device != claim.device_id
            || (!claim.token_hash.is_empty() && completed.token_hash != claim.token_hash)
            || (completed.expires_at_unix_ms != 0 && completed.expires_at_unix_ms < now)
            || claim_public_key(claim) != completed.device_public_key
        {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "pairing candidate mismatch",
            );
        }
        let device = match DeviceId::parse(claim.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                )
            }
        };
        let key: [u8; HYBRID_PUBLIC_KEY_LEN] =
            match completed.device_public_key.as_slice().try_into() {
                Ok(key) => key,
                Err(_) => {
                    return self.reply(
                        request,
                        OnlineStatus::Rejected,
                        ErrorCode::Unauthorized,
                        "pairing key invalid",
                    )
                }
            };
        let cloud = self.hub.service_status().mode == Some(crate::ServiceMode::Cloud);
        let admitted = if cloud {
            self.hub.admit_cloud_paired(&device, &key)
        } else {
            self.hub.admit_paired_device(&device, &key)
        };
        let grant = match admitted {
            Ok(grant) => grant,
            Err(error) => {
                let (code, detail) = hub_error(error);
                return self.reply(request, OnlineStatus::Rejected, code, &detail);
            }
        };
        if let Some(binding) = self.hub.authority() {
            let name = if claim.display_name.is_empty() {
                &completed.display_name
            } else {
                &claim.display_name
            };
            let platform = if claim.platform.is_empty() {
                &completed.platform
            } else {
                &claim.platform
            };
            let (name, platform) =
                crate::store::presence::device_metadata(&claim.device_id, name, platform);
            if self
                .hub
                .store()
                .set_grant_metadata(
                    binding.authority.as_str(),
                    &grant.grant_id,
                    &name,
                    &platform,
                )
                .is_err()
            {
                return self.reply(
                    request,
                    OnlineStatus::Rejected,
                    ErrorCode::Internal,
                    "grant metadata unavailable",
                );
            }
        }
        // COMMIT is the pairing phase that names the grant generation Access
        // is activating. Persist it with the grant so a later stale notice
        // cannot revoke this repaired generation.
        if !self.persist_installed_generation(device.as_str(), claim.grant_generation) {
            return self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Internal,
                "installed grant generation could not be persisted",
            );
        }
        self.completed_pairings
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&claim.claim_id);
        let result = whalerein_proto::PairingClaimResult {
            host_public_key: self.identity.authorization_public_key().to_vec(),
            host_pq_public_key: self.identity.pq_public_key().to_vec(),
            host_fingerprint: self.fingerprint(),
            device_id: completed.device,
            device_public_key: completed.device_public_key[..32].to_vec(),
            device_pq_public_key: completed.device_public_key[32..].to_vec(),
            authorized: true,
            device_auth_hash: completed.device_auth_hash,
            grant_id: grant.grant_id,
            noise_message: Vec::new(),
            status: whalerein_proto::PairingClaimStatus::Committed as i32,
        };
        let mut host = self.reply_empty(request, OnlineStatus::Succeeded);
        host.result_body = result.encode_to_vec();
        host
    }

    fn self_status(&self, request: &HostRequest) -> HostResult {
        use whalerein_proto::{SelfStatus, SelfStatusRequest};
        let denied = || {
            self.reply(
                request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "self-status proof rejected",
            )
        };
        let Ok(frame) = SelfStatusRequest::decode(request.body.as_slice()) else {
            return denied();
        };
        if frame.grant_id.is_empty()
            || frame.grant_id.len() > 128
            || !(16..=64).contains(&frame.challenge.len())
            || DeviceId::parse(frame.device_id.clone()).is_err()
        {
            return denied();
        }

        let now = crate::util::now_unix_ms();
        let challenge = hex::encode(&frame.challenge);
        let pending_id = format!("self-status:{challenge}");
        let key = self
            .hub
            .authority()
            .and_then(|binding| {
                self.hub
                    .store()
                    .self_status_peer(
                        binding.authority.as_str(),
                        &frame.device_id,
                        &frame.grant_id,
                    )
                    .ok()
                    .flatten()
            })
            .and_then(|key| key.try_into().ok());

        let answer = if frame.finish {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(|err| err.into_inner())
                .remove(&pending_id);
            let Some(pending) = pending else {
                return denied();
            };
            if pending.expires_at_unix_ms <= now
                || pending.device != frame.device_id
                || pending.grant_id != frame.grant_id
            {
                return denied();
            }
            let Ok((session, payload)) = pending.handshake.finish(&frame.handshake_frame) else {
                return denied();
            };
            if !payload.is_empty()
                || key.as_ref() != Some(session.peer.as_bytes())
                || pending.device_key != *session.peer.as_bytes()
            {
                return denied();
            }
            let Some(binding) = self.hub.authority() else {
                return denied();
            };
            let Ok(Some(grant)) = self
                .hub
                .store()
                .grant_by_id(binding.authority.as_str(), &frame.grant_id)
            else {
                return denied();
            };
            if grant.device_id != frame.device_id {
                return denied();
            }
            let plaintext = SelfStatus {
                grant_id: frame.grant_id.clone(),
                challenge: frame.challenge.clone(),
                active: grant.revoked_at.is_none(),
                revoked_at_unix_ms: grant.revoked_at.unwrap_or_default(),
                ..Default::default()
            };
            let channel = SecureChannel::new(&challenge, session.keys);
            let Ok(result) = channel.seal_response(
                b"whalerein/v1/self-status/result",
                &plaintext.encode_to_vec(),
            ) else {
                return denied();
            };
            result.encode_to_vec()
        } else {
            if frame.handshake_frame.len() > 4096 {
                return denied();
            }
            let prologue = whalerein_crypto::self_status_prologue(
                &self.host_id,
                &frame.device_id,
                &frame.grant_id,
            );
            let Ok(hello) = IncomingHello::parse(&prologue, &frame.handshake_frame) else {
                return denied();
            };
            if hello.payload() != frame.challenge {
                return denied();
            }
            let mut pending = self.pending.lock().unwrap_or_else(|err| err.into_inner());
            pending.retain(|_, entry| entry.expires_at_unix_ms > now);
            if pending.len() >= MAX_PENDING_HANDSHAKES || pending.contains_key(&pending_id) {
                return denied();
            }
            let Ok((handshake, response)) =
                hello.respond(self.identity.signing(), &frame.challenge)
            else {
                return denied();
            };
            pending.insert(
                pending_id,
                Pending {
                    device: frame.device_id.clone(),
                    grant_id: frame.grant_id.clone(),
                    connection_ref: String::new(),
                    device_key: key.unwrap_or([0; HYBRID_PUBLIC_KEY_LEN]),
                    handshake,
                    expires_at_unix_ms: now + 15_000,
                },
            );
            response
        };
        let mut result = self.reply_empty(request, OnlineStatus::Succeeded);
        result.result_body = SelfStatus {
            grant_id: frame.grant_id,
            challenge: frame.challenge,
            handshake_frame: answer,
            finish: frame.finish,
            ..Default::default()
        }
        .encode_to_vec();
        result
    }

    async fn handshake(&self, request: HostRequest) -> HostResult {
        if self.revocations_pending() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::RevocationsPending,
                "revocation replay pending",
            );
        }
        if request.channel_id.is_empty() || request.device_id.is_empty() || request.body.is_empty()
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "handshake envelope incomplete",
            );
        }
        let device = match DeviceId::parse(request.device_id.clone()) {
            Ok(device) => device,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "device id invalid",
                )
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
        let Some((peer_key, grant_id)) = self.hub.transport_peer(&device).ok().flatten() else {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "device has no active grant",
            );
        };
        let pending = self
            .pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(&request.channel_id);
        let Some(pending) = pending else {
            return self
                .start_handshake(request, device, peer_key, grant_id)
                .await;
        };
        if pending.device != request.device_id
            || pending.grant_id != grant_id
            || pending.connection_ref != request.connection_ref
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "handshake identity changed",
            );
        }
        if pending.expires_at_unix_ms <= crate::util::now_unix_ms() {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Expired,
                "handshake expired",
            );
        }
        let (session, payload) = match pending.handshake.finish(&request.body) {
            Ok(result) => result,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "handshake finish rejected",
                )
            }
        };
        if !payload.is_empty()
            || session.peer.as_bytes() != &pending.device_key
            || pending.device_key != peer_key
        {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                "device key or payload mismatch",
            );
        }
        let channel = Arc::new(SecureChannel::new(request.channel_id.clone(), session.keys));
        let now = crate::util::now_unix_ms();
        self.prune(now);
        // Persist the generation this channel is actually installing before it
        // becomes usable. A stale revocation replay compares against this
        // value, so it must not be inferred from an older handshake.
        if !self.persist_installed_generation(&request.device_id, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Internal,
                "installed grant generation could not be persisted",
            );
        }
        // The registry owns replacement: a reused channel id replaces itself,
        // while idle sibling channels for the same Device are reclaimed and a
        // sibling with a live watch is left alone.
        let _pending = self
            .pending
            .lock()
            .unwrap_or_else(|error| error.into_inner());
        if self.device_revoked(&device, request.grant_generation) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "device revoked",
            );
        }
        if let Err(error) = self.channel_registry.install(
            &request.channel_id,
            &request.device_id,
            grant_id,
            request.connection_ref.clone(),
            channel,
            now,
        ) {
            let (code, detail) = channel_error(error);
            self.record_diagnostic("channel_install_failed", ErrorLayer::Router, detail.clone());
            return self.reply(&request, OnlineStatus::Rejected, code, &detail);
        }
        self.persist_device_activity(&request.device_id, now);
        self.reply_empty(&request, OnlineStatus::Succeeded)
    }

    async fn start_handshake(
        &self,
        request: HostRequest,
        device: DeviceId,
        peer_key: [u8; HYBRID_PUBLIC_KEY_LEN],
        grant_id: String,
    ) -> HostResult {
        let now = crate::util::now_unix_ms();
        self.prune(now);
        {
            let pending = self
                .pending
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if pending.len() >= MAX_PENDING_HANDSHAKES {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::RateLimited,
                    "too many pending handshakes",
                );
            }
        }
        if self.channel_registry.contains(&request.channel_id) {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Conflict,
                "channel already installed",
            );
        }
        let prologue = channel_prologue(
            &self.host_id,
            request.device_id.as_str(),
            &request.channel_id,
        );
        let incoming = match IncomingHello::parse(&prologue, &request.body) {
            Ok(incoming) => incoming,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::Unauthorized,
                    "handshake hello rejected",
                )
            }
        };
        let hello = match ChannelHello::decode(incoming.payload()) {
            Ok(hello) => hello,
            Err(_) => {
                return self.reply(
                    &request,
                    OnlineStatus::Rejected,
                    ErrorCode::InvalidArgument,
                    "hello is not a ChannelHello",
                )
            }
        };
        if hello.device_id != request.device_id || hello.host_id != self.host_id {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "hello identity mismatch",
            );
        }
        if hello.protocol_version != APPLICATION_PROTOCOL {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "application protocol mismatch",
            );
        }
        if hello.routing_version != ROUTING_VERSION {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::ProtocolVersionIncompatible,
                "routing version mismatch",
            );
        }
        if hello.grant_id.is_empty() || hello.grant_id != grant_id {
            return self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                "channel grant mismatch",
            );
        }
        let ready = ChannelReady {
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            protocol_version: APPLICATION_PROTOCOL,
            capabilities: Some(host_capabilities()),
            host_nonce: hex::encode(crate::util::random_bytes(16)),
            receive: Some(whalerein_proto::ReceiveAdvertisement {
                profile: whalerein_proto::TransportProfile::Default as i32,
                budget: Some(whalerein_proto::TransportBudget {
                    packet_bytes: 65536,
                    envelope_bytes: 16 * 1024 * 1024,
                    bulk_concurrency: 4,
                    reserved_bytes: 32 * 1024 * 1024,
                    transfer_timeout_ms: 120_000,
                }),
                connection_generation: next_receive_generation(),
                relay_version: relay_version(),
            }),
            grant_id: grant_id.clone(),
            routing_version: ROUTING_VERSION,
        };
        let (handshake, message) =
            match incoming.respond(self.identity.signing(), &ready.encode_to_vec()) {
                Ok(response) => response,
                Err(_) => {
                    return self.reply(
                        &request,
                        OnlineStatus::Rejected,
                        ErrorCode::Internal,
                        "handshake write failed",
                    )
                }
            };
        self.pending
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .insert(
                request.channel_id.clone(),
                Pending {
                    device: device.as_str().to_string(),
                    connection_ref: request.connection_ref.clone(),
                    grant_id,
                    device_key: peer_key,
                    handshake,
                    expires_at_unix_ms: now + 60_000,
                },
            );
        let mut result = self.reply_empty(&request, OnlineStatus::Succeeded);
        result.result_body = message;
        result
    }

    async fn encrypted(&self, request: HostRequest) -> HostResult {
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
        let response = match self.dispatch(&request, &device, payload).await {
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
        let mut result = self.reply_empty(&request, OnlineStatus::Succeeded);
        let sealed_bytes = sealed.encode_to_vec();
        if sealed_bytes.len() > RESULT_INLINE_LIMIT {
            if let Some(access) = self.access() {
                let session = String::new();
                if let Ok(reference) = access
                    .upload_result_object(
                        &sealed_bytes,
                        &self.host_id,
                        &request.device_id,
                        &session,
                        &request.channel_id,
                        &request.request_id,
                        request.expires_at_unix_ms,
                        request.enrollment_generation,
                        &request.connection_ref,
                        &self.identity,
                    )
                    .await
                {
                    result.result_reference = Some(reference);
                    return result;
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
                            model_read: operations.contains(&OperationKind::ReadState),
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
            request_payload::Payload::UnwatchSession(unwatch) => {
                self.unwatch_session(request, &unwatch)
            }
            request_payload::Payload::CheckVersions(check) => self.check_versions(request, check),
            request_payload::Payload::GetSession(get) => self.get_session(device, get),
            request_payload::Payload::ReadMessageReply(reply) => {
                self.read_message_reply(device, reply).await
            }
            request_payload::Payload::ReadPendingQueue(read) => {
                self.operation(
                    request,
                    device,
                    request_payload::Payload::ReadPendingQueue(read),
                    false,
                    100,
                    0,
                )
                .await
            }
            request_payload::Payload::GetCommandResult(get) => self.get_command_result(device, get),
            request_payload::Payload::ReadSessionModel(read) => {
                self.read_session_model(device, read).await
            }
            request_payload::Payload::ListApprovals(list) => self.list_approvals(device, list),
            request_payload::Payload::ListQuestions(list) => {
                self.list_questions(device, list).await
            }
            request_payload::Payload::GetQuestion(get) => self.get_question(device, get),
            request_payload::Payload::GetApproval(get) => self.get_approval(device, get),
            other => {
                let (snapshot, limit, max_bytes) = match &other {
                    request_payload::Payload::ReadHistory(read) => (
                        read.snapshot,
                        if read.max_messages == 0 {
                            100
                        } else {
                            read.max_messages as usize
                        },
                        read.max_bytes as usize,
                    ),
                    _ => (false, 100, 0),
                };
                match other {
                    request_payload::Payload::OpenAttachment(open) => {
                        self.attachment_open(device, &request.channel_id, &request.trace_id, open)
                            .await
                    }
                    other => {
                        self.operation(request, device, other, snapshot, limit, max_bytes)
                            .await
                    }
                }
            }
        }
    }

    async fn list_questions(
        &self,
        device: &DeviceId,
        request: whalerein_proto::ListQuestions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&request.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let questions = self
            .hub
            .questions(device, Some(&session))
            .map_err(hub_error)?;
        let stamp = question_stamp(session.as_str());
        let batches = questions
            .into_iter()
            .map(|question| question_batch(question, &stamp))
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::QuestionPage(
                whalerein_proto::QuestionPage {
                    batches,
                    next_cursor: String::new(),
                    stamp: Some(stamp),
                    complete: true,
                },
            )),
            ..Default::default()
        })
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
            lifecycle_result_payload(&row).unwrap_or_else(|| {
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

    fn get_question(
        &self,
        device: &DeviceId,
        request: whalerein_proto::GetQuestion,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let id = PublicQuestionId::from_hex(&request.batch_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid question id".into()))?;
        let question = self.hub.question(device, &id).map_err(hub_error)?;
        let stamp = question_stamp(&request.session_id);
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::QuestionBatch(question_batch(
                question, &stamp,
            ))),
            ..Default::default()
        })
    }

    fn list_approvals(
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
            kind: OperationKind::ReadState,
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
        let choice = state.and_then(|state| {
            state.selected_model.map(|model| {
                let (provider, model) = model
                    .split_once('/')
                    .map(|(provider, model)| (provider.to_string(), model.to_string()))
                    .unwrap_or_else(|| (String::new(), model));
                whalerein_proto::ModelChoice {
                    provider,
                    model,
                    effort: state.selected_effort,
                }
            })
        });
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionModel(
                whalerein_proto::SessionModel {
                    next: choice,
                    pending_known: false,
                    ..Default::default()
                },
            )),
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
                projection_id,
            } => {
                committed = Some(whalerein_proto::CommittedMessageRef {
                    session: Some(whalerein_proto::SessionKey {
                        host_id: self.host_id.clone(),
                        session_id: session.as_str().to_string(),
                    }),
                    message_id,
                    source_locator,
                    projection_id,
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
                let blocks = history_blocks(
                    crate::HistoryMessage {
                        message_id: entry.native_id.clone(),
                        role: "user".into(),
                        text: entry.text,
                        blocks: entry.blocks,
                    },
                    &|native| self.seal_attachment(&scope, native),
                );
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
                    delivery_id: String::new(),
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
        snapshot: bool,
        history_limit: usize,
        max_bytes: usize,
        exact: Option<&str>,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let value = receipt
            .result
            .clone()
            .ok_or((ErrorCode::Internal, "history result missing".into()))?;
        let mut page: crate::HistoryPage = serde_json::from_value(value)
            .map_err(|_| (ErrorCode::Internal, "history result invalid".into()))?;
        if let Some(exact) = exact {
            page.messages.retain(|message| message.message_id == exact);
            if page.messages.is_empty() {
                return Err((ErrorCode::NotFound, "message is not committed".into()));
            }
        } else {
            page.messages.truncate(history_limit.max(1));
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
            .map(|message| {
                let blocks = history_blocks(message.clone(), &|native| {
                    self.seal_attachment(&scope, native)
                });
                whalerein_proto::MessageUpsert {
                    message: Some(whalerein_proto::ConversationMessage {
                        message_id: message.message_id,
                        role: role_code(&message.role),
                        blocks,
                        authored_at_unix_ms: 0,
                        delivery_id: String::new(),
                    }),
                    origin: None,
                }
            })
            .collect::<Vec<_>>();
        let from = page
            .next_cursor
            .as_ref()
            .map(|cursor| cursor.0.clone())
            .unwrap_or_else(|| "history-end".to_string());
        let start = "history-start".to_string();
        let mut response = whalerein_proto::HistoryPage {
            session: Some(session),
            batch: Some(whalerein_proto::HistoryBatch {
                from_cursor: start,
                to_cursor: from.clone(),
                batch_id: receipt.operation_id.clone(),
                changes,
                projection_id: "whalerein/hub/v1".into(),
            }),
            cut_cursor: from.clone(),
            complete: page.complete,
            snapshot,
            continuation: from,
            projection_id: "whalerein/hub/v1".into(),
            source: whalerein_proto::HistorySource::Online as i32,
        };
        fit_history_page(&mut response, max_bytes);
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::HistoryPage(response)),
            ..Default::default()
        })
    }

    async fn watch_session(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        watch: whalerein_proto::WatchSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if self.revocations_pending() {
            return Err((
                ErrorCode::RevocationsPending,
                "revocation replay pending".into(),
            ));
        }
        if self.device_revoked(device, request.grant_generation) {
            return Err((ErrorCode::Forbidden, "device revoked".into()));
        }
        let session = PublicSessionId::from_hex(&watch.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        // A replacement watch owns the Device session. Release the superseded
        // entry before acquiring another permit so a client that disappeared
        // cannot leave a stale watch behind. If the replacement aborts, the
        // prepared count is rolled back so the next successful watch never
        // reports a replacement that did not happen.
        let superseded = self
            .channel_registry
            .prepare_watch(&request.device_id, session.as_str());
        let outcome = self
            .watch_session_prepared(request, device, &session, watch, superseded)
            .await;
        if outcome.is_err() {
            self.channel_registry.abort_prepared_watch(
                &request.device_id,
                session.as_str(),
                superseded,
            );
        }
        outcome
    }

    async fn watch_session_prepared(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        session: &PublicSessionId,
        watch: whalerein_proto::WatchSession,
        prepared: usize,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let (channel, outbox) = {
            let channel = self
                .channel_registry
                .channel_for_watch(&request.channel_id, &request.device_id)
                .map_err(|error| {
                    let (code, detail) = channel_error(error);
                    self.record_diagnostic(
                        "watch_channel_rejected",
                        ErrorLayer::Router,
                        detail.clone(),
                    );
                    (code, detail)
                })?;
            let outbox = self.outbox().ok_or((
                ErrorCode::Unavailable,
                "event transport is not ready".into(),
            ))?;
            (channel, outbox)
        };
        let handle = {
            let mut attempts = 0u8;
            loop {
                match self.hub.watch(device, session).await {
                    Ok(handle) => break handle,
                    Err(crate::HubError::Busy) if attempts < 100 => {
                        attempts += 1;
                        tokio::time::sleep(std::time::Duration::from_millis(10)).await;
                    }
                    Err(error) => return Err(hub_error(error)),
                }
            }
        };
        let watch_id = hex::encode(crate::util::random_bytes(16));
        let (cancel, cancel_rx) = tokio::sync::oneshot::channel();
        let key = whalerein_proto::SessionKey {
            host_id: self.host_id.clone(),
            session_id: session.as_str().to_string(),
        };
        let state = whalerein_proto::SessionState {
            session: Some(key.clone()),
            live_epoch: format!("watch:{watch_id}"),
            revision: 0,
            history_head: "history-start".into(),
            run_phase: whalerein_proto::RunPhase::Idle as i32,
            questions: None,
            projection_id: WATCH_PROJECTION.into(),
        };
        // Re-check the channel while installing the entry. A reconnect may
        // have replaced this channel while the Hub watch was starting; the
        // registry checks the same state under the lock it inserts into, so a
        // dead connection can never gain a live watch.
        if let Ok(agent) = self
            .hub
            .session_instance(&request.device_id, session.as_str())
        {
            self.channel_registry
                .associate_session(&request.channel_id, session.as_str(), agent);
        }
        let replaced = self
            .channel_registry
            .install_watch(
                watch_id.clone(),
                &request.channel_id,
                &request.device_id,
                session.as_str(),
                crate::util::now_unix_ms(),
                cancel,
            )
            .map_err(|error| {
                let (code, detail) = channel_error(error);
                self.record_diagnostic("watch_install_failed", ErrorLayer::Router, detail.clone());
                (code, detail)
            })?;
        // Count only an installed replacement, not a preparation that later
        // aborted or was pruned.
        self.record_watch_replacements(prepared + replaced);
        let context = WatchContext {
            registry: Arc::clone(&self.channel_registry),
            outbox,
            channel,
            host_id: self.host_id.clone(),
            device_id: request.device_id.clone(),
            watch_id: watch_id.clone(),
            session: key,
            identity: self.identity.clone(),
            authority: self
                .hub
                .authority()
                .map(|binding| binding.authority.as_str().to_string())
                .unwrap_or_default(),
            instance: self
                .hub
                .session_instance(&request.device_id, session.as_str())
                .unwrap_or_default(),
            session_authorities: Arc::clone(&self.session_authorities),
        };
        let registry = Arc::clone(&self.channel_registry);
        let cleanup_id = watch_id.clone();
        tokio::spawn(async move {
            run_watch(handle.events, cancel_rx, context).await;
            // A watch whose source closed (withdrawn session, adapter drop)
            // removes itself so `CheckVersions` cannot observe a dead watch.
            registry.remove_watch(&cleanup_id, None);
        });
        let questions = watch
            .interests
            .as_ref()
            .filter(|interests| interests.questions)
            .map(|_| whalerein_proto::QuestionDescriptor {
                availability: whalerein_proto::QuestionAvailability::Available as i32,
                unavailable_code: String::new(),
                stamp: Some(question_stamp(session.as_str())),
            });
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::WatchReady(
                whalerein_proto::WatchReady {
                    watch_id,
                    state: Some(state),
                    lease_ms: 60_000,
                    questions,
                },
            )),
            ..Default::default()
        })
    }

    fn check_versions(
        &self,
        request: &HostRequest,
        check: whalerein_proto::CheckVersions,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let session = PublicSessionId::from_hex(&check.session_id)
            .map_err(|_| (ErrorCode::InvalidArgument, "invalid session id".into()))?;
        let watch = self.channel_registry.watch_for(
            &request.device_id,
            &request.channel_id,
            session.as_str(),
        );
        let Some(watch_id) = watch else {
            return Err((ErrorCode::NotFound, "watch is not active".into()));
        };
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::VersionChecks(
                whalerein_proto::VersionChecks {
                    checks: vec![whalerein_proto::VersionCheck {
                        watch_id: watch_id.clone(),
                        revision: 0,
                        run_phase: whalerein_proto::RunPhase::Idle as i32,
                        live_epoch: format!("watch:{watch_id}"),
                        history_head: "history-end".into(),
                        projection_id: WATCH_PROJECTION.into(),
                        questions: None,
                    }],
                },
            )),
            ..Default::default()
        })
    }

    fn unwatch_session(
        &self,
        request: &HostRequest,
        unwatch: &whalerein_proto::UnwatchSession,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        // Unwatch is scoped to the authenticated Device. A watch id minted for
        // another Device (or already replaced) is ignored, not removed. It
        // shares the one removal path so cancellation cannot drift from
        // replacement and channel close.
        self.channel_registry
            .remove_watch(&unwatch.watch_id, Some(&request.device_id));
        Ok(ResponsePayload::default())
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
        let sessions = page
            .iter()
            .cloned()
            .map(|session| proto_session(&public_id, &capabilities, session))
            .collect();
        Ok(ResponsePayload {
            payload: Some(response_payload::Payload::SessionList(SessionList {
                sessions,
                next_cursor,
            })),
            ..Default::default()
        })
    }

    async fn attachment_open(
        &self,
        device: &DeviceId,
        channel_id: &str,
        trace_id: &str,
        open: whalerein_proto::OpenAttachment,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        if open.attachment_ref.len() > whalerein_proto::IdKind::Attachment.max_bytes() {
            return Err((
                ErrorCode::InvalidArgument,
                "attachment reference is too large".into(),
            ));
        }
        let session = open.session.clone().ok_or((
            ErrorCode::InvalidArgument,
            "attachment session is missing".into(),
        ))?;
        let public_session = PublicSessionId::from_hex(&session.session_id).map_err(|_| {
            (
                ErrorCode::InvalidArgument,
                "attachment session is invalid".into(),
            )
        })?;
        // Both the cache-hit and the materialize path run this exact check. A
        // cached object must never outlive a revoked grant, a deleted session,
        // an unchecked instance, hidden inventory or withdrawn shared-store
        // consent. A transiently unavailable instance or stale session only
        // rejects the open; it does not invalidate the object.
        let (binding, _grant, instance, _target_session, _attached) = match self
            .hub
            .attachment_target(device, &session.session_id)
            .await
        {
            Ok(target) => target,
            Err(error) => {
                // Permanent authorization loss (the instance is no longer
                // checked, inventory visibility or shared-store consent
                // changed, or the session is gone) releases the cached
                // objects and fences the conversation scope before
                // rejecting the open.
                //
                // Transient target failures are different: an offline
                // instance or a temporarily stale session says nothing
                // about whether the cached object is still authorized.
                // Evicting it would turn a short agent restart into a
                // cache-wide invalidation, so those errors only reject
                // this open.
                if matches!(
                    error,
                    HubError::NotChecked | HubError::ScopeDenied | HubError::SessionNotFound
                ) {
                    self.delete_session_attachments(&session.session_id).await;
                }
                return Err(hub_error(error));
            }
        };
        let instance = instance.public_id;
        let scope =
            self.attachment_scope(device.as_str(), Some(&public_session), Some(&instance))?;
        debug_assert_eq!(scope.authority, binding.authority.as_str());
        let native_ref = crate::transport::attachment_handle::open(
            &self.identity,
            &open.attachment_ref,
            &scope,
            crate::util::now_unix_ms(),
        )
        .map_err(|_| {
            (
                ErrorCode::NotFound,
                "attachment handle is invalid or expired".into(),
            )
        })?;

        // A history entry that carries native byte metadata is enough to name
        // the object. Look it up before opening a native handle so the common
        // cache hit never touches the adapter at all.
        if native_ref.bytes.is_some() {
            let cache_key = attachment_cache_key(
                &self.host_id,
                &scope.authority,
                &instance,
                &session.session_id,
                device.as_str(),
                &native_ref,
                native_ref.bytes.unwrap_or_default(),
            );
            if let Some(metadata) = self
                .cached_attachment_for(
                    &scope.authority,
                    &cache_key,
                    &session,
                    &open.attachment_ref,
                    device,
                    trace_id,
                )
                .await?
            {
                return Ok(attachment_open_response(metadata));
            }
        }

        // One flight per native attachment occurrence: concurrent opens for the
        // same attachment share one native open, spool and Access upload even
        // when each carries a freshly sealed handle.
        let flight_key = attachment_flight_key(
            &self.host_id,
            &scope.authority,
            &instance,
            &session.session_id,
            device.as_str(),
            &native_ref,
        );
        let flight = {
            let mut flights = self
                .attachment_flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            match flights.get(&flight_key) {
                Some(existing) => Arc::clone(existing),
                None => {
                    let flight = Arc::new(AttachmentFlight::new());
                    flights.insert(flight_key.clone(), Arc::clone(&flight));
                    self.metrics.flight_started();
                    flight
                }
            }
        };
        let result = flight
            .get_or_init(|| async {
                self.materialize_attachment(
                    device,
                    channel_id,
                    &scope.authority,
                    &instance,
                    &session,
                    &open.attachment_ref,
                    &native_ref,
                    trace_id,
                )
                .await
            })
            .await
            .clone();
        {
            let mut flights = self
                .attachment_flights
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            if flights
                .get(&flight_key)
                .is_some_and(|current| Arc::ptr_eq(current, &flight))
            {
                flights.remove(&flight_key);
                self.metrics.flight_finished();
            }
        }
        Ok(attachment_open_response(result?))
    }

    /// Return one attachment object, using the durable cache when possible.
    #[allow(clippy::too_many_arguments)]
    async fn materialize_attachment(
        &self,
        device: &DeviceId,
        channel_id: &str,
        authority: &str,
        instance: &str,
        session: &whalerein_proto::SessionKey,
        attachment_ref: &str,
        native_ref: &crate::NativeAttachmentRef,
        trace_id: &str,
    ) -> Result<whalerein_proto::AttachmentMetadata, (ErrorCode, String)> {
        // The pre-flight lookup normally covers byte-bearing handles. Repeat it
        // inside the flight so a concurrent winner that populated the cache in
        // between is reused instead of uploading a duplicate.
        if native_ref.bytes.is_some() {
            let cache_key = attachment_cache_key(
                &self.host_id,
                authority,
                instance,
                &session.session_id,
                device.as_str(),
                native_ref,
                native_ref.bytes.unwrap_or_default(),
            );
            if let Some(metadata) = self
                .cached_attachment_for(
                    authority,
                    &cache_key,
                    session,
                    attachment_ref,
                    device,
                    trace_id,
                )
                .await?
            {
                return Ok(metadata);
            }
        }

        let opened = self
            .hub
            .attachment_open(device, &session.session_id, native_ref)
            .await
            .map_err(hub_error)?;
        let mut guard = OpenAttachmentGuard::new(Arc::clone(&self.hub), device, &opened.handle);
        let cache_key = attachment_cache_key(
            &self.host_id,
            authority,
            instance,
            &session.session_id,
            device.as_str(),
            native_ref,
            opened.size,
        );
        // A handle without native byte metadata only reveals the cache identity
        // after the open. Close it immediately on a hit so no native handle
        // outlives the request.
        if let Some(metadata) = self
            .cached_attachment_for(
                authority,
                &cache_key,
                session,
                attachment_ref,
                device,
                trace_id,
            )
            .await?
        {
            guard.close(false).await;
            return Ok(metadata);
        }
        self.metrics.cache_miss();
        let mut key = [0u8; 32];
        let mut nonce = [0u8; 7];
        crate::util::fill_random(&mut key);
        crate::util::fill_random(&mut nonce);
        let max_bytes = self.attachment_max_bytes.load(Ordering::Relaxed);
        // Every fallible step stays inside this block. The guard is closed once
        // after the block settles, on both the success and the error path.
        let spooled = async {
            let access = self.access().ok_or((
                ErrorCode::Unavailable,
                "attachment object transport is not configured".into(),
            ))?;
            // The declared size can come from the opened handle or the history
            // entry. A zero value means unknown; the first pull's total size is
            // the last trustworthy source before spooling starts.
            let mut chunk = self
                .hub
                .attachment_pull(device, &opened.handle, 0, NATIVE_ATTACHMENT_CHUNK_BYTES)
                .await
                .map_err(hub_error)?;
            let declared = if opened.size > 0 {
                Some(opened.size)
            } else {
                native_ref.bytes.filter(|bytes| *bytes > 0)
            };
            let expected = declared.or_else(|| (chunk.total_size > 0).then_some(chunk.total_size));
            if let Some(expected) = expected {
                if expected > max_bytes {
                    return Err((
                        ErrorCode::PayloadTooLarge,
                        "attachment exceeds the Host size limit".into(),
                    ));
                }
            } else if !chunk.data.is_empty() {
                return Err((
                    ErrorCode::PayloadDigestMismatch,
                    "attachment size is unknown".into(),
                ));
            }
            // AAD is bound to the plaintext byte count Core will use. The
            // expected count is verified against the spooled bytes below, so a
            // wrong declaration can never produce a cacheable object.
            let aad = attachment_aad(&nonce, expected.unwrap_or(0));
            let mut spooler = crate::transport::attachment_spool::Spooler::create_in(
                &self.spool_dir,
                &key,
                &nonce,
                &aad,
            )
            .map_err(|_| (ErrorCode::Internal, "attachment spool failed".into()))?;
            #[cfg(test)]
            if self.spool_fail_next.swap(false, Ordering::SeqCst) {
                spooler
                    .fail_writes()
                    .map_err(|_| (ErrorCode::Internal, "attachment spool failed".into()))?;
            }
            let mut plaintext_bytes = 0u64;
            loop {
                plaintext_bytes = plaintext_bytes
                    .checked_add(chunk.data.len() as u64)
                    .ok_or((ErrorCode::Internal, "attachment size overflow".into()))?;
                if plaintext_bytes > max_bytes {
                    return Err((
                        ErrorCode::PayloadTooLarge,
                        "attachment exceeds the Host size limit".into(),
                    ));
                }
                spooler
                    .push(&chunk.data)
                    .map_err(|_| (ErrorCode::Internal, "attachment spool write failed".into()))?;
                if chunk.final_chunk {
                    break;
                }
                if chunk.data.is_empty() {
                    return Err((ErrorCode::Internal, "attachment made no progress".into()));
                }
                let offset = chunk
                    .offset
                    .checked_add(chunk.data.len() as u64)
                    .ok_or((ErrorCode::Internal, "attachment offset overflow".into()))?;
                chunk = self
                    .hub
                    .attachment_pull(
                        device,
                        &opened.handle,
                        offset,
                        NATIVE_ATTACHMENT_CHUNK_BYTES,
                    )
                    .await
                    .map_err(hub_error)?;
            }
            let spooled = spooler
                .finish()
                .map_err(|_| (ErrorCode::Internal, "attachment spool finish failed".into()))?;
            if let Some(expected) = expected {
                if spooled.plaintext_bytes != expected {
                    return Err((
                        ErrorCode::PayloadDigestMismatch,
                        "attachment size does not match its declaration".into(),
                    ));
                }
            }
            Ok::<_, (ErrorCode, String)>((spooled, access))
        }
        .await;
        guard.close(false).await;
        let (spooled, access) = spooled?;
        // Access, the returned metadata and the durable cache row share one
        // effective expiry. Access rejects an expiry beyond its configured
        // retention instead of silently shortening it.
        let expires_at = crate::util::now_unix_ms() + self.attachment_ttl_ms;
        // One stable key per attachment object. Access's wire field still calls
        // this `partId`, but the Host models one object rather than a part.
        let attachment_object_key = hex::encode(sha256_bytes(attachment_ref.as_bytes()));
        let object = access
            .upload_attachment_file(
                spooled.file(),
                spooled.ciphertext_bytes,
                &spooled.ciphertext_sha256,
                &self.host_id,
                device.as_str(),
                &session.session_id,
                channel_id,
                &attachment_object_key,
                expires_at,
                trace_id,
                &self.identity,
            )
            .await
            .map_err(|error| {
                self.metrics.upload_failure(match error {
                    AccessError::Transport(_) => UploadFailureReason::Transport,
                    AccessError::Rejected { .. } | AccessError::InvalidBody => {
                        UploadFailureReason::Rejected
                    }
                });
                (
                    ErrorCode::Unavailable,
                    "attachment object upload failed".into(),
                )
            })?;
        let _ = std::fs::remove_file(&spooled.path);
        let plaintext_bytes = spooled.plaintext_bytes;
        let metadata = whalerein_proto::AttachmentMetadata {
            session: Some(session.clone()),
            attachment_ref: attachment_ref.to_string(),
            media_type: crate::transport::attachment_media::normalize_media_type(
                &opened.media_type,
            ),
            name: opened.name,
            size: plaintext_bytes,
            policy: Some(attachment_policy(plaintext_bytes)),
            transfer_id: hex::encode(crate::util::random_bytes(16)),
            expires_at_unix_ms: expires_at,
            object: Some(whalerein_proto::AttachmentObject {
                object: Some(object),
                key: key.to_vec(),
                nonce: nonce.to_vec(),
                plaintext_sha256: spooled.plaintext_sha256.to_vec(),
                plaintext_bytes: spooled.plaintext_bytes,
            }),
        };
        // The object is already uploaded and readable; failing to persist the
        // cache entry only costs one future re-upload.
        self.persist_attachment_object(
            authority,
            &cache_key,
            device.as_str(),
            &session.session_id,
            &metadata,
            &key,
            expires_at,
        );
        Ok(metadata)
    }

    /// Load one durable cache entry, prove the Access object still exists and
    /// restamp it for the current open.
    ///
    /// `404` and `409` are definitive deaths: the old Access object is deleted,
    /// the local row is removed only if it still names that exact object, and
    /// the caller re-materializes. Provider/network failures are retried a
    /// bounded number of times and then fail closed with `Unavailable`; a
    /// transient outage must never be converted into serving a stale reference.
    #[allow(clippy::too_many_arguments)]
    async fn cached_attachment_for(
        &self,
        authority: &str,
        cache_key: &str,
        session: &whalerein_proto::SessionKey,
        attachment_ref: &str,
        device: &DeviceId,
        trace_id: &str,
    ) -> Result<Option<whalerein_proto::AttachmentMetadata>, (ErrorCode, String)> {
        let mut metadata = match self.cached_attachment(authority, cache_key) {
            AttachmentCacheLookup::Hit(metadata) => *metadata,
            AttachmentCacheLookup::Dead { object_id, reason } => {
                self.evict_dead_attachment(
                    authority,
                    cache_key,
                    object_id.as_deref(),
                    device,
                    trace_id,
                    reason,
                )
                .await;
                return Ok(None);
            }
            AttachmentCacheLookup::Miss => return Ok(None),
        };
        let Some(object_id) = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.object_id.clone())
            .filter(|object_id| !object_id.is_empty())
        else {
            self.evict_dead_attachment(
                authority,
                cache_key,
                None,
                device,
                trace_id,
                "missing object reference",
            )
            .await;
            return Ok(None);
        };
        if let Some(access) = self.access() {
            let outcome = self
                .verify_attachment_with_cache(&access, &object_id, device, trace_id)
                .await?;
            match outcome {
                VerifyOutcome::Found => {}
                VerifyOutcome::Missing => {
                    self.evict_dead_attachment(
                        authority,
                        cache_key,
                        Some(&object_id),
                        device,
                        trace_id,
                        "verify missing",
                    )
                    .await;
                    return Ok(None);
                }
                VerifyOutcome::Mismatch => {
                    self.evict_dead_attachment(
                        authority,
                        cache_key,
                        Some(&object_id),
                        device,
                        trace_id,
                        "verify mismatch",
                    )
                    .await;
                    return Ok(None);
                }
            }
        }
        // Core rejects metadata whose session or reference differs from the
        // request, and a fresh history read always carries a fresh sealed
        // reference.
        metadata.session = Some(session.clone());
        metadata.attachment_ref = attachment_ref.to_string();
        // A row written by an older build may carry an empty or parameterized
        // media type. Normalize on the way out too so a cache hit can never
        // reproduce the permanent Core failure.
        metadata.media_type =
            crate::transport::attachment_media::normalize_media_type(&metadata.media_type);
        self.metrics.cache_hit();
        Ok(Some(metadata))
    }

    /// Verify one object once per short TTL window, with bounded retries for
    /// transport and 5xx failures.
    async fn verify_attachment_with_cache(
        &self,
        access: &crate::transport::access::AccessClient,
        object_id: &str,
        device: &DeviceId,
        trace_id: &str,
    ) -> Result<VerifyOutcome, (ErrorCode, String)> {
        let now = crate::util::now_unix_ms();
        if let Some(outcome) = self.verify_cache.get(object_id, now) {
            return Ok(outcome);
        }
        let mut last_error = None;
        for attempt in 0..3 {
            match access
                .verify_attachment_object(
                    object_id,
                    &self.host_id,
                    device.as_str(),
                    trace_id,
                    &self.identity,
                )
                .await
            {
                Ok(outcome) => {
                    match outcome {
                        VerifyOutcome::Found => self.metrics.verify_found(),
                        VerifyOutcome::Missing | VerifyOutcome::Mismatch => {
                            self.metrics.verify_missing()
                        }
                    }
                    self.verify_cache
                        .insert(object_id, outcome, crate::util::now_unix_ms());
                    return Ok(outcome);
                }
                Err(error) => {
                    last_error = Some(error);
                    if attempt < 2 {
                        tokio::time::sleep(std::time::Duration::from_millis(
                            50 * (attempt as u64 + 1),
                        ))
                        .await;
                    }
                }
            }
        }
        let label = last_error
            .as_ref()
            .map(Self::access_error_label)
            .unwrap_or("unknown");
        self.metrics.verify_error();
        logging::warn(
            LogFields::new("attachment", "verify_failed_closed")
                .with_error_code("attachment_verify_unavailable"),
            &format!(
                "attachment verify failed closed object={} class={label}",
                Self::object_label(object_id)
            ),
        );
        Err((
            ErrorCode::Unavailable,
            "attachment object verification is unavailable".into(),
        ))
    }

    /// Delete one dead cache object and its local row.
    ///
    /// The Access delete is best effort: a concurrent cleanup may already have
    /// removed the object, and a provider failure must not stop the local row
    /// from being dropped so the next open re-materializes.
    #[allow(clippy::too_many_arguments)]
    async fn evict_dead_attachment(
        &self,
        authority: &str,
        cache_key: &str,
        object_id: Option<&str>,
        device: &DeviceId,
        trace_id: &str,
        reason: &str,
    ) {
        if let Some(object_id) = object_id.filter(|object_id| !object_id.is_empty()) {
            self.metrics.reupload();
            // A verify-derived negative result is exactly what suppresses an
            // immediate second verify of a still-referenced dead object. Only
            // other evictions (corrupt row, explicit invalidation) forget it.
            if !matches!(reason, "verify missing" | "verify mismatch") {
                self.verify_cache.invalidate(object_id);
            }
            if let Some(access) = self.access() {
                if let Err(error) = access
                    .delete_attachment_object(
                        object_id,
                        &self.host_id,
                        device.as_str(),
                        trace_id,
                        &self.identity,
                    )
                    .await
                {
                    logging::warn(
                        LogFields::new("attachment", "object_delete_failed")
                            .with_error_code("attachment_object_delete_failed"),
                        &format!(
                            "attachment delete failed object={} class={}",
                            Self::object_label(object_id),
                            Self::access_error_label(&error)
                        ),
                    );
                }
            }
        }
        // Conditional on the exact object generation: a verify result for an
        // old object must never delete a row another open just wrote.
        let deleted = match object_id.filter(|object_id| !object_id.is_empty()) {
            Some(object_id) => self
                .hub
                .store()
                .delete_attachment_object_versioned(authority, cache_key, object_id)
                .unwrap_or(false),
            None => self
                .hub
                .store()
                .delete_attachment_object(authority, cache_key)
                .is_ok(),
        };
        logging::info(
            LogFields::new("attachment", "cache_evicted"),
            &format!(
                "attachment cache evicted key={} object={} reason={reason} deleted={deleted}",
                Self::cache_key_label(cache_key),
                object_id.map(Self::object_label).unwrap_or_default()
            ),
        );
    }

    fn cached_attachment(&self, authority: &str, cache_key: &str) -> AttachmentCacheLookup {
        let store = self.hub.store();
        let now = crate::util::now_unix_ms();
        let row = match store.attachment_object(authority, cache_key, now) {
            Ok(Some(row)) => row,
            Ok(None) => return AttachmentCacheLookup::Miss,
            Err(error) => {
                logging::warn(
                    LogFields::new("attachment", "cache_read_failed")
                        .with_error_code("attachment_cache_read_failed"),
                    &format!(
                        "attachment cache read failed key={} error={error}",
                        Self::cache_key_label(cache_key)
                    ),
                );
                return AttachmentCacheLookup::Miss;
            }
        };
        let object_id = Some(row.object_id.clone()).filter(|object_id| !object_id.is_empty());
        let key = match crate::transport::attachment_object::open_key(
            &self.identity,
            cache_key,
            &row.key_sealed,
        ) {
            Ok(key) => key,
            Err(_) => {
                return AttachmentCacheLookup::Dead {
                    object_id,
                    reason: "sealed key",
                };
            }
        };
        let metadata = match crate::transport::attachment_object::open_metadata(
            &self.identity,
            cache_key,
            &row.object_id,
            &row.metadata,
            key,
        ) {
            Ok(metadata) => metadata,
            Err(_) => {
                return AttachmentCacheLookup::Dead {
                    object_id,
                    reason: "sealed metadata",
                };
            }
        };
        // The row lifetime and the referenced Access object lifetime are
        // normally identical. Re-check the reference itself so a row written by
        // an older version can never hand out an already expired object.
        let payload_expires_at = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.expires_at_unix_ms);
        let payload_expired = payload_expires_at.is_none_or(|expires| expires <= now);
        if metadata.expires_at_unix_ms <= now || payload_expired {
            return AttachmentCacheLookup::Dead {
                object_id,
                reason: "expired",
            };
        }
        // A cache hit that leaves the client less than the safety margin has no
        // usable download budget. Re-materialize now instead of handing out an
        // object that expires mid-fetch.
        let remaining = row
            .expires_at_unix_ms
            .min(metadata.expires_at_unix_ms)
            .min(payload_expires_at.unwrap_or(i64::MAX))
            .saturating_sub(now);
        if remaining <= self.attachment_min_remaining_ms {
            return AttachmentCacheLookup::Dead {
                object_id,
                reason: "near expiry",
            };
        }
        AttachmentCacheLookup::Hit(Box::new(metadata))
    }

    /// Stable, bounded log label for one cache key. The raw key is a digest of
    /// native identifiers and never appears in logs.
    fn cache_key_label(cache_key: &str) -> String {
        hex::encode(&sha256_bytes(cache_key.as_bytes())[..8])
    }

    /// Bounded log label for one Access object id.
    fn object_label(object_id: &str) -> String {
        object_id.chars().take(16).collect()
    }

    /// A stable, identifier-free label for one failed verify attempt. The raw
    /// transport error can contain the provider URL, so only its class is logged.
    fn access_error_label(error: &crate::transport::access::AccessError) -> &'static str {
        use crate::transport::access::AccessError;
        match error {
            AccessError::Transport(_) => "transport",
            AccessError::Rejected { .. } => "rejected",
            AccessError::InvalidBody => "invalid body",
        }
    }

    /// Run one attachment maintenance pass with an injected clock.
    ///
    /// The background loop calls this hourly; tests and operational tooling can
    /// call it directly with a deterministic `now`.
    pub async fn run_attachment_maintenance_at(&self, now_unix_ms: i64) {
        attachment_maintenance_once(&self.hub, now_unix_ms, &self.metrics, false).await;
    }

    /// Test-only: make the next spool write fail like a full disk.
    #[cfg(test)]
    pub(crate) fn fail_next_spool_writes(&self) {
        self.spool_fail_next.store(true, Ordering::SeqCst);
    }

    /// Test-only: lower the local admission limit without touching the
    /// process environment (which is shared by parallel tests).
    #[cfg(test)]
    pub(crate) fn set_attachment_max_bytes_for_test(&self, max_bytes: u64) {
        self.attachment_max_bytes.store(max_bytes, Ordering::SeqCst);
    }

    /// Delete every cached object bound to one conversation and, when any
    /// cached row was actually removed, fence the scope at Access.
    ///
    /// Called when a session is deleted or revoked and when inventory
    /// visibility or shared-store consent is lost. Object deletion and fence
    /// are both best effort with structured logging; the local rows are always
    /// removed first so a dead scope is never served from this Host again.
    ///
    /// The fence is conditional on this call having removed at least one row.
    /// A session with no cached objects has nothing to protect: the caller is
    /// often an `attachment_open` for an unknown or unauthorized session id,
    /// and fencing those would let any reader create one indefinite Access
    /// fence row per arbitrary id. When rows do exist, the local delete decides
    /// the fence even if the Access object delete failed, because the row is
    /// gone from this Host either way.
    pub async fn delete_session_attachments(&self, session_id: &str) -> usize {
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        let authority = binding.authority.as_str();
        let rows = self
            .hub
            .store()
            .attachment_objects_for_session(authority, session_id)
            .unwrap_or_default();
        let removed = self.purge_attachment_rows(&rows).await;
        if removed > 0 {
            self.fence_attachment_scope(session_id).await;
            logging::info(
                LogFields::new("attachment", "scope_released"),
                &format!(
                    "attachment scope released session={} rows={removed}",
                    Self::cache_key_label(session_id)
                ),
            );
        }
        removed
    }

    /// Delete every cached object bound to one device, used when a grant is
    /// revoked.
    ///
    /// Only the revoked device's rows and Access objects are released. The
    /// shared conversation scope is deliberately left unfenced: Access commits
    /// the grant revocation before notifying this Host and enforces ownership
    /// per object, so fencing the scope would add no protection for the revoked
    /// device while invalidating other devices' cached objects in the same
    /// conversation.
    pub async fn delete_device_attachments(&self, device_id: &str) -> usize {
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        let removed = purge_device_attachments_with(
            &self.hub,
            &binding.authority,
            self.access().as_ref(),
            &self.identity,
            &self.host_id,
            device_id,
            &self.verify_cache,
        )
        .await;
        if removed > 0 {
            logging::info(
                LogFields::new("attachment", "device_released"),
                &format!(
                    "attachment device released device={} rows={removed}",
                    Self::cache_key_label(device_id)
                ),
            );
        }
        removed
    }

    async fn purge_attachment_rows(&self, rows: &[crate::store::AttachmentObjectRow]) -> usize {
        let Some(binding) = self.hub.authority() else {
            return 0;
        };
        purge_attachment_rows_with(
            &self.hub,
            &binding.authority,
            self.access().as_ref(),
            &self.identity,
            &self.host_id,
            rows,
            &self.verify_cache,
        )
        .await
    }

    async fn fence_attachment_scope(&self, scope: &str) {
        let Some(access) = self.access() else {
            return;
        };
        if let Err(error) = access
            .fence_attachment_scope(&self.host_id, scope, &self.identity)
            .await
        {
            logging::warn(
                LogFields::new("attachment", "fence_failed")
                    .with_error_code("attachment_fence_failed"),
                &format!(
                    "attachment fence failed scope={} class={}",
                    Self::cache_key_label(scope),
                    Self::access_error_label(&error)
                ),
            );
        }
    }

    /// Drop one durable attachment object cache entry.
    ///
    /// This is the single invalidation path for a cache entry that may no
    /// longer be trustworthy. It is deliberately narrow: it only removes the
    /// Host's local row; it never deletes the Access/COS object, because a
    /// second device may still be reading it or a retry may still be in
    /// flight.
    ///
    /// [`cached_attachment_for`](Self::cached_attachment_for) calls this after
    /// the provider-backed verify route answers `404`. That route proves the
    /// object is gone without presigning a download, so the next open
    /// re-materializes it.
    ///
    /// Returns `false` only when the Host has no active authority or the store
    /// rejected the delete.
    pub fn invalidate_attachment_cache(&self, cache_key: &str) -> bool {
        let Some(binding) = self.hub.authority() else {
            return false;
        };
        let authority = binding.authority.as_str();
        if let Ok(Some(row)) =
            self.hub
                .store()
                .attachment_object(authority, cache_key, crate::util::now_unix_ms())
        {
            if !row.object_id.is_empty() {
                self.verify_cache.invalidate(&row.object_id);
            }
        }
        self.invalidate_attachment_cache_at(authority, cache_key, None)
    }

    /// Delete one local cache row, optionally only when it still names the
    /// expected Access object generation.
    fn invalidate_attachment_cache_at(
        &self,
        authority: &str,
        cache_key: &str,
        object_id: Option<&str>,
    ) -> bool {
        match object_id.filter(|object_id| !object_id.is_empty()) {
            Some(object_id) => self
                .hub
                .store()
                .delete_attachment_object_versioned(authority, cache_key, object_id)
                .unwrap_or(false),
            None => self
                .hub
                .store()
                .delete_attachment_object(authority, cache_key)
                .is_ok(),
        }
    }

    /// Test-only: expire one cache row without waiting for its real TTL.
    #[cfg(test)]
    pub(crate) fn set_attachment_cache_expiry(
        &self,
        authority: &str,
        cache_key: &str,
        expires_at_unix_ms: i64,
    ) {
        let _ =
            self.hub
                .store()
                .set_attachment_object_expiry(authority, cache_key, expires_at_unix_ms);
    }

    #[allow(clippy::too_many_arguments)]
    fn persist_attachment_object(
        &self,
        authority: &str,
        cache_key: &str,
        device_id: &str,
        session_id: &str,
        metadata: &whalerein_proto::AttachmentMetadata,
        key: &[u8; 32],
        expires_at_unix_ms: i64,
    ) {
        let object_id = metadata
            .object
            .as_ref()
            .and_then(|object| object.object.as_ref())
            .map(|reference| reference.object_id.clone())
            .unwrap_or_default();
        let sealed = match crate::transport::attachment_object::seal_metadata(
            &self.identity,
            cache_key,
            &object_id,
            metadata,
        ) {
            Ok(sealed) => sealed,
            Err(_) => {
                logging::warn(
                    LogFields::new("attachment", "metadata_seal_failed")
                        .with_error_code("attachment_metadata_unavailable"),
                    &format!(
                        "attachment cache metadata seal failed key={}",
                        Self::cache_key_label(cache_key)
                    ),
                );
                return;
            }
        };
        let row = crate::store::AttachmentObjectRow {
            cache_key: cache_key.to_string(),
            object_id,
            device_id: device_id.to_string(),
            session_id: session_id.to_string(),
            metadata: sealed,
            key_sealed: crate::transport::attachment_object::seal_key(
                &self.identity,
                cache_key,
                key,
            ),
            expires_at_unix_ms,
        };
        let _ = self.hub.store().upsert_attachment_object(authority, &row);
    }

    async fn operation(
        &self,
        request: &HostRequest,
        device: &DeviceId,
        payload: request_payload::Payload,
        snapshot: bool,
        history_limit: usize,
        max_bytes: usize,
    ) -> Result<ResponsePayload, (ErrorCode, String)> {
        let (kind, target, payload) = map_operation(payload)?;
        let metric_kind = kind.clone();
        let is_history = kind == OperationKind::ReadHistory;
        let is_queue_list = kind == OperationKind::QueueList;
        let queue_session = match &target {
            OperationTarget::Session(session) => Some(session.clone()),
            _ => None,
        };
        let exact = match &payload {
            OperationPayload::ReadHistory { exact, .. } => exact.clone(),
            _ => None,
        };
        let is_answer = kind == OperationKind::AnswerQuestion;
        let is_models = kind == OperationKind::ListModels;
        let is_create = kind == OperationKind::CreateSession;
        let is_fork = kind == OperationKind::Fork;
        let answer_batch = match &payload {
            OperationPayload::Question { public_id, .. } => Some(public_id.as_str().to_string()),
            _ => None,
        };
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
            deadline_ms: 30_000,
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
                if is_history {
                    return self.history_response(
                        &receipt,
                        device.as_str(),
                        snapshot,
                        history_limit,
                        max_bytes,
                        exact.as_deref(),
                    );
                }
                if is_answer {
                    if let Some(batch_id) = answer_batch {
                        return Ok(ResponsePayload {
                            payload: Some(response_payload::Payload::QuestionReceipt(
                                whalerein_proto::QuestionReceipt {
                                    batch_id,
                                    phase: whalerein_proto::QuestionPhase::QuestionSettled as i32,
                                },
                            )),
                            ..Default::default()
                        });
                    }
                }
                if is_create || is_fork {
                    let session_id = receipt
                        .result
                        .as_ref()
                        .and_then(|value| value.get("session_id"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    let parent_session_id = receipt
                        .result
                        .as_ref()
                        .and_then(|value| value.get("parent_session_id"))
                        .and_then(|value| value.as_str())
                        .unwrap_or_default()
                        .to_string();
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::LifecycleReceipt(
                            whalerein_proto::LifecycleReceipt {
                                session_id,
                                operation: if is_fork { "fork" } else { "create" }.into(),
                                disposition: whalerein_proto::LifecycleDisposition::Ready as i32,
                                phase: "COMPLETE".into(),
                                parent_session_id,
                                operation_id: receipt.operation_id.clone(),
                                ..Default::default()
                            },
                        )),
                        ..Default::default()
                    });
                }
                if is_models {
                    let catalog: crate::ModelCatalog = receipt
                        .result
                        .clone()
                        .and_then(|value| serde_json::from_value(value).ok())
                        .unwrap_or(crate::ModelCatalog { models: Vec::new() });
                    return Ok(ResponsePayload {
                        payload: Some(response_payload::Payload::ModelCatalog(model_catalog(
                            catalog,
                        ))),
                        ..Default::default()
                    });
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

fn model_catalog(catalog: crate::ModelCatalog) -> whalerein_proto::ModelCatalog {
    let models = catalog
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
        .collect();
    whalerein_proto::ModelCatalog {
        default_selection: None,
        groups: vec![whalerein_proto::ModelProvider {
            id: "synthetic".into(),
            name: "Synthetic".into(),
            models,
        }],
        failures: Vec::new(),
        effect_scope: "source".into(),
        complete: true,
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
    session: crate::VisibleSession,
) -> whalerein_proto::SessionSummary {
    whalerein_proto::SessionSummary {
        session_id: session.session_id.as_str().to_string(),
        title: session.title,
        created_at_unix_ms: 0,
        updated_at_unix_ms: session.updated_at_unix_ms,
        instance_id: instance_id.to_string(),
        source_capabilities: Some(source_capabilities(operations)),
        ..Default::default()
    }
}

fn history_blocks(
    message: crate::HistoryMessage,
    seal: &dyn Fn(&crate::NativeAttachmentRef) -> String,
) -> Vec<whalerein_proto::ContentBlock> {
    use whalerein_proto::content_block::Content;
    let fallback = crate::HistoryMessage {
        message_id: message.message_id.clone(),
        role: message.role.clone(),
        text: message.text.clone(),
        blocks: Vec::new(),
    };
    let blocks = if message.blocks.is_empty() {
        vec![crate::HistoryBlock::Text {
            text: fallback.text,
        }]
    } else {
        message.blocks
    };
    blocks
        .into_iter()
        .map(|block| whalerein_proto::ContentBlock {
            block_id: match &block {
                crate::HistoryBlock::Text { .. } => "text",
                crate::HistoryBlock::Reasoning { .. } => "reasoning",
                crate::HistoryBlock::ToolActivity(activity) => &activity.call_id,
                crate::HistoryBlock::Notice(_) => "notice",
                crate::HistoryBlock::Attachment(_) => "attachment",
            }
            .into(),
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

fn fit_history_page(page: &mut whalerein_proto::HistoryPage, max_bytes: usize) {
    if max_bytes == 0 || page.encoded_len() <= max_bytes {
        return;
    }
    let Some(batch) = page.batch.as_mut() else {
        return;
    };
    // Keep the page valid while dropping the largest trailing content. The
    // retained prefix is marked so clients know the page was bounded.
    while batch.encoded_len() > max_bytes {
        let Some(change) = batch.changes.last_mut() else {
            break;
        };
        let Some(message) = change.message.as_mut() else {
            batch.changes.pop();
            continue;
        };
        if message.blocks.len() > 1 {
            message.blocks.pop();
        } else if !message.blocks.is_empty() {
            message.blocks.clear();
        } else {
            batch.changes.pop();
        }
    }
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

fn event_batch(
    from: Option<&crate::HistoryCursor>,
    messages: Vec<crate::HistoryMessage>,
    to: &crate::HistoryCursor,
    seal: &dyn Fn(&crate::NativeAttachmentRef) -> String,
) -> whalerein_proto::HistoryBatch {
    let changes = messages
        .into_iter()
        .map(|message| {
            let blocks = history_blocks(message.clone(), seal);
            whalerein_proto::MessageUpsert {
                message: Some(whalerein_proto::ConversationMessage {
                    message_id: message.message_id,
                    role: role_code(&message.role),
                    blocks,
                    authored_at_unix_ms: 0,
                    delivery_id: String::new(),
                }),
                origin: None,
            }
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
    registry: Arc<ChannelRegistry>,
    outbox: mpsc::UnboundedSender<Outbound>,
    channel: Arc<SecureChannel>,
    host_id: String,
    device_id: String,
    watch_id: String,
    session: whalerein_proto::SessionKey,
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

async fn run_watch(
    mut events: mpsc::Receiver<crate::RoutedEvent>,
    mut cancel: tokio::sync::oneshot::Receiver<()>,
    context: WatchContext,
) {
    let WatchContext {
        registry,
        outbox,
        channel,
        host_id,
        device_id,
        watch_id,
        session,
        identity,
        authority,
        instance,
        session_authorities,
    } = context;
    let live_epoch = format!("watch:{watch_id}");
    let mut live_seq = 0u64;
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
            }
        } else {
            Outbound::Event {
                device_id: device_id.clone(),
                envelope,
            }
        };
        if outbox.send(outbound).is_err() {
            return false;
        }
        registry.note_watch_delivery(&watch_id, created_at);
        true
    };
    loop {
        tokio::select! {
            _ = &mut cancel => return,
            event = events.recv() => {
                match event {
                    Some(crate::RoutedEvent::HistoryBatch { from, messages, cursor, .. }) => {
                        let update = whalerein_proto::SessionUpdate {
                            watch_id: watch_id.clone(),
                            session: Some(session.clone()),
                            payload: Some(whalerein_proto::session_update::Payload::History(
                                event_batch(
                                    from.as_ref(),
                                    messages,
                                    &cursor,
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
                    }
                    Some(crate::RoutedEvent::Live { attempt, update, .. }) => {
                        live_seq += 1;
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
                    Some(crate::RoutedEvent::HistoryReset { reason, .. }) => {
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
                                reason: "session_withdrawn".into(),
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
            // Delivery mode is an adapter concern: the operation is one send
            // and a capable source decides whether it starts, steers or queues.
            Ok((
                OperationKind::Send,
                target,
                OperationPayload::SendText {
                    text: send.text,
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
                None
            };
            Ok((
                OperationKind::ReadHistory,
                target,
                OperationPayload::ReadHistory {
                    cursor,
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
            let id = PublicQuestionId::from_hex(&answer.batch_id)
                .map_err(|_| (ErrorCode::InvalidArgument, "invalid question id".into()))?;
            let selected = answer
                .answers
                .first()
                .map(|item| item.selected.clone())
                .unwrap_or_default();
            let free_text = answer.answers.first().and_then(|item| item.custom.clone());
            Ok((
                OperationKind::AnswerQuestion,
                session(&answer.session_id)?,
                OperationPayload::Question {
                    public_id: id,
                    answer: crate::QuestionAnswer {
                        selected,
                        free_text,
                    },
                },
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
        P::GetCommandResult(_) | P::ReadSessionModel(_) => Some(OperationKind::ReadState),
        P::ReadMessageReply(_) => Some(OperationKind::ReadMessageReply),
        P::WatchSession(_) | P::UnwatchSession(_) => Some(OperationKind::Watch),
        P::ListApprovals(_) | P::GetApproval(_) => Some(OperationKind::Approve),
        P::ListQuestions(_) | P::GetQuestion(_) => Some(OperationKind::AnswerQuestion),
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

fn hub_error(error: HubError) -> (ErrorCode, String) {
    match error {
        HubError::Unauthorized => (ErrorCode::Unauthorized, "device unauthorized".into()),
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
        Some("invalid_request") => ErrorCode::InvalidArgument,
        Some("capability_missing") => ErrorCode::UnsupportedCapability,
        Some("instance_not_checked") | Some("scope_denied") | Some("right_denied") => {
            ErrorCode::Forbidden
        }
        Some("protocol_mismatch") => ErrorCode::ProtocolVersionIncompatible,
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
        delivery_modes: if has("queue_list") {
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
}
