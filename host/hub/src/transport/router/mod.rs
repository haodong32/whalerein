//! Host request router for the relay wire.
//!
//! The router owns SIGMA-I channel state, opens encrypted query/command frames,
//! dispatches into the Hub service and seals the response. It is independent of
//! the WebSocket client so the same logic is exercised by in-process tests.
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
mod live;
mod owner;
mod pairing;
mod question;
mod send_attachments;
mod wait;
mod watch;

pub(crate) use live::{LiveLane, LIVE_OUTBOUND_CAPACITY};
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
    request_payload, response_payload, validate_id, ChannelFinish, ChannelHello, ChannelReady,
    EncryptedFrame, ErrorCode, HostRequest, HostResult, IdKind, ListSessions, OnlineStatus,
    PairingFinish, Ping, Pong, RequestKind, RequestPayload, ResponsePayload, SessionList,
    SessionProof, SourceAvailability, SourceCatalog, SourceInstance,
};

use super::access::{AccessError, VerifyOutcome};
use super::attachment_metrics::{AttachmentMetrics, UploadFailureReason};
use super::crypto::{
    channel_prologue, request_aad, CryptoError, HostIdentity, RequestAad, SecureChannel,
};
use super::dispatcher::DevicePathDispatcher;
#[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
use super::preview_trace;
use crate::observe::health::{HealthProbe, HealthServer};
use crate::observe::logging::{self, LogFields};
use crate::observe::metrics::{HubMetrics, OperationOutcome};
use crate::observe::Diagnostics;
use crate::runtime::channel::{ChannelInstall, ChannelRegistry, RegistryError};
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

/// Relay link state derived from the WebSocket lifecycle, never from credential or
/// route presence. A Host with a route but no live WebSocket handshake is still connecting.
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
    /// Desensitized session transition for Access to forward to Cloud. It
    /// carries no plaintext content and travels on the reliable control class.
    SessionAlert {
        signal: whalerein_proto::SessionAlertSignal,
    },
    /// Lossy preview frame; Access routes it on the device live channel.
    Live {
        device_id: String,
        envelope: whalerein_proto::EventEnvelope,
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview: Option<preview_trace::Preview>,
    },
}

/// One-shot control-overflow signal shared by outbox producers and the
/// transport loop.
///
/// `Notify` wakes an idle loop, while the flag keeps the pending condition
/// visible when several `select!` branches are ready at once. That makes an
/// overflow deterministic: the loop handles it once, logs one diagnostic, and
/// an alert dequeued in the same wake is carried to the replacement connection
/// instead of being written to a connection about to be recycled.
#[derive(Default)]
pub(crate) struct OverflowSignal {
    pending: AtomicBool,
    notify: tokio::sync::Notify,
}

impl OverflowSignal {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Mark the control queue overflowed and wake the transport loop.
    pub(crate) fn signal(&self) {
        self.pending.store(true, Ordering::SeqCst);
        self.notify.notify_one();
    }

    /// Consume a pending overflow signal. Exactly one caller observes `true`.
    pub(crate) fn take(&self) -> bool {
        self.pending.swap(false, Ordering::SeqCst)
    }

    /// Future that resolves when an overflow is signalled.
    pub(crate) fn notified(&self) -> impl std::future::Future<Output = ()> + '_ {
        self.notify.notified()
    }
}

#[derive(Clone)]
pub(crate) struct Outbox {
    /// Reliable control class: device watch/catalog events and session alerts.
    pub(crate) sender: mpsc::Sender<Outbound>,
    /// Dedicated best-effort live lane for previews (control never enters it).
    pub(crate) live: Arc<LiveLane>,
    pub(crate) overflow: Arc<OverflowSignal>,
    /// Weak link to the optional direct-path table. The router owns the
    /// dispatcher; a `Weak` here prevents a reference cycle with this outbox.
    /// `None` keeps the relay-only behavior of an outbox built without a
    /// router (tests and embedded use).
    pub(crate) direct: Option<Weak<DevicePathDispatcher>>,
    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    pub(crate) preview_trace: Option<Arc<preview_trace::Queue>>,
}

impl Outbox {
    #[allow(unused_mut)] // The trace path consumes the optional preview metadata.
    fn send(&self, mut outbound: Outbound) -> Result<bool, ()> {
        // Data plane first: a registered direct path owns best-effort `event`
        // and `live` frames. The attempt is strictly non-blocking and returns
        // `false` on every fallback condition, so the relay code below keeps its
        // exact semantics (control overflow signal, live-lane eviction result
        // and benchmark preview admission) whenever direct delivery is not
        // possible. `SessionAlert` never enters this branch: it belongs to the
        // reliable Access/Cloud control class.
        if self.try_send_direct(&outbound) {
            return Ok(true);
        }
        let live = matches!(outbound, Outbound::Live { .. });
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        let admission = self
            .preview_trace
            .as_ref()
            .map(|trace| trace.admission(&mut outbound));
        if live {
            let dropped = self.live.push(outbound);
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            if let Some(admission) = admission {
                admission.accepted();
            }
            // A full live lane keeps the incoming preview and drops the oldest
            // pending one (best effort). `Ok(false)` reports that a preview was
            // lost to eviction; the lane never blocks or requests a reconnect.
            return Ok(!dropped);
        }
        match self.sender.try_send(outbound) {
            Ok(()) => {
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                if let Some(admission) = admission {
                    admission.accepted();
                }
                Ok(true)
            }
            Err(mpsc::error::TrySendError::Full(_)) => {
                // Control delivery is authoritative. Reconnect so clients
                // detect the gap and recover through their watch baseline.
                self.overflow.signal();
                Err(())
            }
            Err(mpsc::error::TrySendError::Closed(_)) => Err(()),
        }
    }

    /// Send one attempt lifecycle live frame (`Started` / `Ended`). It travels
    /// on the live lane to preserve ordering with preview frames, but sits
    /// outside the evictable preview budget so sustained delta bursts cannot
    /// displace it.
    pub(crate) fn send_live_lifecycle(&self, outbound: Outbound) -> Result<bool, ()> {
        if self.try_send_direct(&outbound) {
            return Ok(true);
        }
        let dropped = self.live.push_lifecycle(outbound);
        Ok(!dropped)
    }

    /// Attempt one strictly non-blocking direct delivery.
    ///
    /// `true` means the frame was handed to a direct path; `false` means the
    /// caller must use the Access relay. This never evicts the dispatcher itself
    /// (the dispatcher evicts a failed path internally), so a detached anchor
    /// cannot leave this outbox pointing at a stale table.
    fn try_send_direct(&self, outbound: &Outbound) -> bool {
        let Some(dispatcher) = self.direct.as_ref().and_then(Weak::upgrade) else {
            return false;
        };
        // No registered path is the production Phase 1 default: return before
        // cloning the envelope so relay-only traffic stays allocation-neutral.
        if !dispatcher.has_registered_paths() {
            return false;
        }
        match outbound {
            Outbound::Event {
                device_id,
                envelope,
            } => dispatcher.try_send_event(device_id, envelope.clone()),
            Outbound::Live {
                device_id,
                envelope,
                ..
            } => dispatcher.try_send_live(device_id, envelope.clone()),
            // Reliability-critical control traffic stays on the Access anchor.
            Outbound::SessionAlert { .. } => false,
        }
    }
}

/// Identity of the Cloud-signed authority staged for one pending managed
/// handshake.
///
/// The permit itself lives in [`HostRouter::session_authorities`] keyed by App
/// session, and a renewal may legitimately replace that entry between SIGMA-I
/// Msg 1 and Msg 3. The pending handshake therefore keeps the exact identity it
/// authorized with, so Msg 3 verifies the App-session proof against the permit
/// that arrived with *this* hello instead of whatever happens to be staged when
/// the finish arrives.
#[derive(Clone)]
struct StagedAuthority {
    session_id: String,
    authority_id: String,
    /// Immutable App-session proof key bound by the staged permit.
    session_proof_public_key: [u8; 32],
    /// Signed permit expiry, re-checked at Msg 3 instead of trusting `prune()`.
    expires_at_unix_ms: i64,
}

struct Pending {
    device: String,
    connection_ref: String,
    grant_id: String,
    device_key: [u8; HYBRID_PUBLIC_KEY_LEN],
    handshake: Responder,
    expires_at_unix_ms: i64,
    offline_epoch: u64,
    /// `ChannelHello.catalog_changed_events` captured at hello time and
    /// installed on the channel at finish.
    catalog_changed_events: bool,
    /// Cloud-signed authority staged by `ChannelHello.scoped_authority` in
    /// Msg 1. `None` for standalone/legacy sessions, which keep the empty Msg 3
    /// payload and the pre-existing behavior. When present, Msg 3 must carry a
    /// matching `SessionProof`.
    authority: Option<StagedAuthority>,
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

/// Local owner notice for a pairing claim this Host admitted because the
/// matching invitation was still displayed in the Pairing window.
///
/// The desktop shell installs [`PairingCompletionHook`] so its window can show
/// the paired device without polling the owner snapshot.
#[derive(Clone, Debug, PartialEq, Eq)]
pub struct StandalonePairingCompletion {
    pub device_id: String,
    pub display_name: String,
}

/// Callback installed by the desktop shell. It runs on the relay task that
/// served FINISH, so it must stay cheap and must never block.
pub type PairingCompletionHook = Arc<dyn Fn(StandalonePairingCompletion) + Send + Sync>;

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
/// above the WebSocket packet budget and below the envelope budget so Access stages
/// the ciphertext as a relay object instead of inline WebSocket traffic.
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

/// Build the terminal fork receipt shared by the direct dispatch reply and
/// recovery from a journal row whose native outcome is uncertain. The parent
/// public session is the only reconcile key a client can act on.
fn fork_lifecycle_response(
    operation_id: &str,
    disposition: whalerein_proto::LifecycleDisposition,
    reason_code: &str,
    parent_session_id: &str,
) -> ResponsePayload {
    ResponsePayload {
        payload: Some(response_payload::Payload::LifecycleReceipt(
            whalerein_proto::LifecycleReceipt {
                operation: "fork".into(),
                disposition: disposition as i32,
                operation_id: operation_id.into(),
                phase: "NATIVE".into(),
                reason_code: reason_code.into(),
                reconcile_mode: "PARENT_SESSION_ID".into(),
                reconcile_key: parent_session_id.into(),
                ..Default::default()
            },
        )),
        ..Default::default()
    }
}

/// Recover the uncertain Fork lifecycle receipt from a journal row. The stored
/// public session is the requested parent; an admitted row is still in flight
/// and must stay generic, while a definitely rejected row keeps its error.
fn fork_unknown_recovery_payload(row: &crate::store::JournalRow) -> Option<Vec<u8>> {
    if row.state != crate::store::JournalState::Unknown
        || row.kind != OperationKind::Fork.wire_code()
    {
        return None;
    }
    let parent = row
        .public_session
        .as_deref()
        .and_then(|id| PublicSessionId::from_hex(id).ok())?;
    Some(
        fork_lifecycle_response(
            &row.operation_id,
            whalerein_proto::LifecycleDisposition::Unknown,
            "NATIVE_OUTCOME_UNCERTAIN",
            parent.as_str(),
        )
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
/// same `Ok` or `Err` result; the entry is removed once the last caller leaves
/// (including cancellation), so a failed or abandoned flight is never cached.
type AttachmentFlight =
    tokio::sync::OnceCell<Result<whalerein_proto::AttachmentMetadata, (ErrorCode, String)>>;

/// One shared flight and the number of callers still waiting on it. The map
/// entry and its `flights` gauge live until the last caller leaves, so a
/// cancelled leader cannot strand the entry.
struct AttachmentFlightEntry {
    flight: Arc<AttachmentFlight>,
    waiters: usize,
}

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
    // Staged prompt files are short-lived: the Agent reads them during the turn
    // that references them. A directory idle past the TTL belongs to a session
    // that will never read it again. The sweep is keyed by the Hub data
    // directory, so an injected test clock only ever touches its own Host.
    let swept = crate::transport::staging::cleanup_stale(
        &hub.config().state_dir,
        now,
        crate::transport::staging::DEFAULT_TTL_MS,
    );
    if swept > 0 {
        logging::info(
            LogFields::new("attachment", "staging_sweep"),
            &format!("attachment staging sweep removed session_dirs={swept}"),
        );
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

async fn run_attachment_maintenance(
    hub: std::sync::Weak<Hub>,
    metrics: Arc<AttachmentMetrics>,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let interval = std::time::Duration::from_secs(60 * 60);
    loop {
        if *shutdown.borrow() {
            return;
        }
        let Some(hub) = hub.upgrade() else {
            return;
        };
        attachment_maintenance_once(&hub, crate::util::now_unix_ms(), &metrics, true).await;
        drop(hub);
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(interval) => {}
        }
    }
}

/// Coalesces Host-level catalog invalidations (Agent presence or Session
/// lifecycle changes) and broadcasts a lightweight encrypted
/// `HostCatalogChanged` frame to each connected Device channel whose
/// `ChannelHello.catalog_changed_events` advertised support. Older clients
/// reject a payload with no known variant, so a channel that did not opt in
/// receives nothing.
async fn run_catalog_broadcaster(
    hub: std::sync::Weak<Hub>,
    channels: Arc<ChannelRegistry>,
    outbox: Arc<Mutex<Option<Outbox>>>,
    catalog_version: Arc<AtomicU64>,
    host_id: String,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    let mut rx = {
        let Some(hub) = hub.upgrade() else {
            return;
        };
        hub.subscribe_catalog_changes()
    };
    let coalesce = std::time::Duration::from_millis(200);
    loop {
        if *shutdown.borrow() {
            return;
        }
        let recv = tokio::select! {
            _ = shutdown.changed() => return,
            recv = rx.recv() => recv,
        };
        match recv {
            Ok(()) | Err(tokio::sync::broadcast::error::RecvError::Lagged(_)) => {}
            Err(tokio::sync::broadcast::error::RecvError::Closed) => return,
        }
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(coalesce) => {}
        }
        while matches!(
            rx.try_recv(),
            Ok(()) | Err(tokio::sync::broadcast::error::TryRecvError::Lagged(_))
        ) {}
        if hub.upgrade().is_none() {
            return;
        }
        let Some(active_outbox) = outbox
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
        else {
            continue;
        };
        let targets = channels.catalog_event_channels();
        if targets.is_empty() {
            continue;
        }
        let version = catalog_version.fetch_add(1, Ordering::SeqCst) + 1;
        let payload = whalerein_proto::EventPayload {
            update: None,
            watch_closed: None,
            catalog_changed: Some(whalerein_proto::HostCatalogChanged { version }),
        };
        let encoded = payload.encode_to_vec();
        let created_at = crate::util::now_unix_ms();
        for (device_id, channel) in targets {
            let aad = crate::transport::crypto::EventAad {
                host_id: &host_id,
                device_id: &device_id,
                channel_id: channel.channel_id(),
                created_at_unix_ms: created_at,
            };
            let Ok(frame) =
                channel.seal_event(&crate::transport::crypto::event_aad(&aad), &encoded)
            else {
                continue;
            };
            let envelope = whalerein_proto::EventEnvelope {
                host_id: host_id.clone(),
                device_id: device_id.clone(),
                channel_id: channel.channel_id().to_string(),
                nonce: frame.nonce,
                ciphertext: frame.ciphertext,
                created_at_unix_ms: created_at,
                // Stable diagnostic value for pre-marker clients that still
                // special-case it; current readers route by `catalog_changed`.
                trace_id: "catalog".to_owned(),
                relay_version: relay_version(),
                payload_reference: None,
                catalog_changed: true,
            };
            // The hint is a reliable event: a full outbox must recycle the
            // connection (so clients resynchronize) instead of silently
            // dropping the invalidation while the socket is backpressured.
            let _ = active_outbox.send(Outbound::Event {
                device_id,
                envelope,
            });
        }
    }
}

/// Cadence for local first-page inventory reconciliation while at least one
/// Device channel is connected. Idle Hosts with zero connected clients skip
/// every tick without touching local Agents or SQLite.
const CATALOG_RECONCILE_INTERVAL: std::time::Duration = std::time::Duration::from_secs(5);

async fn run_catalog_reconciler(
    hub: std::sync::Weak<Hub>,
    channels: Arc<ChannelRegistry>,
    interval: std::time::Duration,
    mut shutdown: tokio::sync::watch::Receiver<bool>,
) {
    loop {
        if *shutdown.borrow() {
            return;
        }
        tokio::select! {
            _ = shutdown.changed() => return,
            _ = tokio::time::sleep(interval) => {}
        }
        let Some(hub) = hub.upgrade() else {
            return;
        };
        if !channels.has_connected_device_channel() {
            continue;
        }
        let _ = hub.reconcile_live_catalog().await;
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
    /// The single-use invitation the local owner is currently displaying in the
    /// Pairing window (lowercase hex SHA-256 of the invitation token).
    ///
    /// A FINISH is only admitted while this value matches its claim, which makes
    /// the open window the proof of consent: closing the window or minting a new
    /// invitation replaces the value, so a stale QR can no longer be redeemed.
    active_pairing_token: Mutex<Option<String>>,
    /// Owner notification for a claim admitted by the open window. Unset in
    /// embedded relays that have no owner UI.
    pairing_completion: Mutex<Option<PairingCompletionHook>>,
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
    /// Host session-alert lane counters, registered into [`HubMetrics`] when
    /// the app runtime installs it.
    alert_metrics: Arc<crate::transport::alert_metrics::AlertMetrics>,
    authority_public_key: Mutex<Option<[u8; 32]>>,
    session_authorities: Arc<Mutex<HashMap<String, whalerein_proto::ScopedAuthority>>>,
    cloud_route: Mutex<Option<CloudRoute>>,
    /// Set only when this router is composed as the relay for an explicitly
    /// selected Standalone service. A placeholder authority binding or a
    /// Cloud-composed router never satisfies Standalone readiness.
    standalone_selected: AtomicBool,
    route_challenge: String,
    outbox: Arc<Mutex<Option<Outbox>>>,
    /// Optional direct data-plane paths keyed by `(device_id, channel_id)`.
    /// Present but empty until a direct transport registers one, so the
    /// relay-only production configuration behaves exactly as before.
    pub(crate) dispatcher: Arc<DevicePathDispatcher>,
    catalog_version: Arc<AtomicU64>,
    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
    preview_trace: std::sync::OnceLock<Arc<preview_trace::Capture>>,
    access: Arc<Mutex<Option<crate::transport::access::AccessClient>>>,
    /// Host-owned directory metadata reported in `HostReady` (`display_name` and
    /// `os_family`). Set explicitly by a self-hosted profile; the Cloud path keeps
    /// its legacy environment fallback.
    host_directory: Mutex<Option<(String, String)>>,
    attachment_flights: Mutex<HashMap<String, AttachmentFlightEntry>>,
    spool_dir: std::path::PathBuf,
    attachment_ttl_ms: i64,
    attachment_min_remaining_ms: i64,
    attachment_max_bytes: AtomicU64,
    attachment_native_chunk_bytes: u32,
    verify_cache: Arc<crate::transport::attachment_verify_cache::AttachmentVerifyCache>,
    metrics: Arc<AttachmentMetrics>,
    maintenance_started: AtomicBool,
    /// Set once when the Cloud relay composition enables background session
    /// alert detection. A standalone Host never enables it.
    session_alerts_started: AtomicBool,
    /// Monitor-owned retained session-alert buffer, shared with the monitor
    /// task so graceful WebSocket shutdown can close and count it.
    retained_session_alerts: Mutex<Option<session_alerts::PendingAlerts>>,
    /// Serializes revocation notice application and owns the per-connection
    /// `revocations_pending` fence. Handshake, pairing and watch are fenced
    /// on every WebSocket connect until the last in-flight notice of a fully
    /// successful final replay opens the gate under the batch lock.
    revocation_gate: RevocationGate,
    /// WebSocket link lifecycle. Only a live WS handshake can move this to ready.
    relay_link: AtomicU8,
    /// Sliding 10-minute window of abnormal WebSocket disconnects / failed connects.
    disconnect_times: Mutex<std::collections::VecDeque<std::time::Instant>>,
    /// Timestamp when the current WebSocket connection became `LINK_READY`.
    ready_since: Mutex<Option<std::time::Instant>>,
    /// Woken when abnormal disconnects cross the urgent migration threshold (>= 3).
    disconnect_notify: Arc<tokio::sync::Notify>,
    /// Cooperative shutdown signal for the background loops spawned by this
    /// router. A transport rebuild replaces the router while the Hub process
    /// lives on, so dropping the router signals its loops to exit cleanly.
    shutdown_tx: tokio::sync::watch::Sender<bool>,
    #[cfg(test)]
    spool_fail_next: AtomicBool,
}

impl Drop for HostRouter {
    fn drop(&mut self) {
        let _ = self.shutdown_tx.send(true);
    }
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
        self.with_router(|router| {
            router.is_standalone_selected()
                && router.hub.service_status().mode == Some(ServiceMode::Standalone)
        })
        .unwrap_or(false)
    }

    fn snapshot(&self) -> RuntimeSnapshot {
        self.with_router(HostRouter::observability_snapshot)
            .unwrap_or_default()
    }
}

/// Per-relay-connection revocation replay state.
///
/// A WebSocket connect starts a new epoch. Every notice registers in flight before
/// it waits for the apply lock, so a final notice that wins the lock while an
/// earlier notice is still queued cannot open the gate. The gate opens only
/// when the last in-flight notice leaves, the final notice succeeded, and no
/// persistence/revoke work in the batch failed.
#[derive(Default)]
struct RevocationGate {
    epoch: AtomicU64,
    in_flight: AtomicUsize,
    pending: AtomicBool,
    batch: Mutex<RevocationBatch>,
}

#[derive(Default)]
struct RevocationBatch {
    epoch: u64,
    final_applied: bool,
    failed: bool,
}

impl RevocationGate {
    fn is_pending(&self) -> bool {
        self.pending.load(Ordering::SeqCst)
    }

    #[cfg(test)]
    fn set_pending(&self, pending: bool) {
        let _batch = self.lock();
        self.pending.store(pending, Ordering::SeqCst);
    }

    /// Start a new authoritative replay epoch, discarding the previous
    /// batch's verdict and arming the fence atomically under the batch lock.
    /// Notices from the previous epoch keep running but can no longer open the
    /// gate.
    fn reset(&self) {
        let mut batch = self.lock();
        let epoch = self.epoch.fetch_add(1, Ordering::SeqCst) + 1;
        batch.epoch = epoch;
        batch.final_applied = false;
        batch.failed = false;
        self.pending.store(true, Ordering::SeqCst);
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

    /// End one notice's in-flight registration. If this was the last in-flight
    /// notice of a fully successful final replay for the current epoch, opens
    /// the fence atomically while holding the batch lock and returns `true`.
    fn leave(&self) -> bool {
        let remaining = self
            .in_flight
            .fetch_sub(1, Ordering::SeqCst)
            .saturating_sub(1);
        if remaining != 0 {
            return false;
        }
        let batch = self.lock();
        let open = batch.epoch == self.epoch.load(Ordering::SeqCst)
            && batch.final_applied
            && !batch.failed;
        if open {
            self.pending.store(false, Ordering::SeqCst);
        }
        open
    }
}

mod handlers;
mod helpers;
mod session_alerts;

pub(crate) use helpers::*;
pub use session_alerts::SessionAlertConfig;
mod requests;
mod revocation;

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
            session_proof_public_key: vec![1, 2, 3],
            policy_revision: "5".into(),
            issued_at_unix_ms: 10,
            expires_at_unix_ms: 20,
            key_id: "key-1".into(),
            signature: Vec::new(),
            auth_version: "whalerein/v1/scoped-authority-v2".into(),
        };
        assert_eq!(
            authority_canonical(&authority),
            "whalerein/v1/scoped-authority-v2\n|auth-1\n|issuer\n|audience\n|local\n|ws-1\n|host-1\n|device-1\n|session-1\n|AQID\n|5\n|10\n|20\n|key-1"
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

#[cfg(test)]
mod session_proof_canonical_tests {
    use super::session_proof_canonical;

    /// The Host must reproduce the byte-exact canonical text Core signs and
    /// Access verifies. Core's
    /// `crates/core/src/access/http/session_proof_tests.rs` pins the same
    /// string, so a drift on either side fails locally instead of in e2e.
    #[test]
    fn session_proof_canonical_matches_the_core_and_access_contract() {
        let hash = [0u8; 32];
        assert_eq!(
            session_proof_canonical(
                "session-1",
                "host-1",
                "device-1",
                "channel-1",
                &hash,
                1_700_000_000_000,
                1_700_000_030_000,
            ),
            "whalerein/v1/session-proof|session-1|host-1|device-1|channel-1|AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA|1700000000000|1700000030000"
        );
    }

    /// Golden signature produced by the independent Core fixture key
    /// (`crates/core/src/access/http/session_proof_tests.rs`). The Host verifies
    /// the same bytes with the raw Ed25519 public key embedded in that fixture's
    /// PKCS#8 document, proving the verifier accepts exactly what Core signs.
    #[test]
    fn session_proof_signature_matches_the_core_fixture() {
        use base64::Engine as _;
        use ed25519_dalek::{Signature, SigningKey, VerifyingKey};

        // PKCS#8 seed and embedded public key of the Core fixture document.
        let seed: [u8; 32] = [
            0x40, 0x55, 0x5f, 0xcf, 0xe1, 0xb6, 0xad, 0x96, 0x44, 0xfc, 0xad, 0xcf, 0x77, 0x46,
            0x72, 0x10, 0x55, 0xfe, 0x5e, 0x4f, 0xef, 0x56, 0xb5, 0x2a, 0x9b, 0x80, 0x72, 0x69,
            0xc8, 0x3f, 0xa6, 0x72,
        ];
        let public: [u8; 32] = [
            0x5d, 0x6a, 0x8e, 0xd9, 0x55, 0xd5, 0x05, 0x28, 0xaf, 0x37, 0xd2, 0x87, 0x79, 0x5f,
            0xeb, 0x17, 0xee, 0x5f, 0x16, 0xdf, 0xc5, 0x80, 0xa7, 0xef, 0xb0, 0xf3, 0xe9, 0x33,
            0xb1, 0x49, 0x29, 0xcb,
        ];
        let signing = SigningKey::from_bytes(&seed);
        assert_eq!(signing.verifying_key().to_bytes(), public);

        let hash = [0u8; 32];
        let canonical = session_proof_canonical(
            "session-1",
            "host-1",
            "device-1",
            "channel-1",
            &hash,
            1_700_000_000_000,
            1_700_000_030_000,
        );
        let signature = base64::engine::general_purpose::URL_SAFE_NO_PAD
            .decode("3OjP2K7k06XZdOnaCjcz9aXeHNw9Dqea41uUOiei_5U5JNvDIf_Biii4leS6l8sef92yEXlam0IOuGMAFzXeBw")
            .unwrap();
        let key = VerifyingKey::from_bytes(&public).unwrap();
        key.verify_strict(
            canonical.as_bytes(),
            &Signature::from_bytes(&signature.try_into().unwrap()),
        )
        .expect("the Host verifier accepts the Core fixture signature");
    }
}

impl HostRouter {
    /// The fixture suppresses exactly one successful command reply after the
    /// command ran and persisted, so recovery has to come from the Host journal
    /// instead of a retried submission.
    #[cfg(feature = "test-support")]
    fn apply_fixture_command_reply_drop(
        &self,
        command_id: &str,
        kind: RequestKind,
        result: Option<HostResult>,
    ) -> Option<HostResult> {
        let result = result?;
        if kind != RequestKind::Command || result.status != OnlineStatus::Succeeded as i32 {
            return Some(result);
        }
        let mut state = self
            .fixture_reply_drop
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if state.take_dropped_command(command_id) {
            return None;
        }
        Some(result)
    }

    #[cfg(not(feature = "test-support"))]
    fn apply_fixture_command_reply_drop(
        &self,
        _command_id: &str,
        _kind: RequestKind,
        result: Option<HostResult>,
    ) -> Option<HostResult> {
        result
    }
}
