//! One device connection per Host.
//!
//! The device subscribes to the target Host's channels over WebSocket
//! (`host/<host>/device/<device>/event` and control lanes); every session's
//! frames arrive there. A connection therefore belongs to the Host, not to a
//! session: sessions attach to it, read the frames tagged with their session
//! id, and detach without disturbing it.
//!
//! ```text
//! Connecting -> Connected (relay subscribed, Hub online or presence unknown)
//! Connected <-> Offline (relay stays subscribed; Hub presence flips, no code)
//! Connected -> Reconnecting (WebSocket dropped) -> Connecting ...
//! any -> Offline { code } (terminal: TLS, credentials, revocation)
//! ```
//!
//! `Connected` requires the relay to acknowledge the control and live channel
//! subscriptions; reaching HTTPS alone never counts. Relay readiness and Hub
//! presence are tracked as two internal facts and projected onto the existing
//! public [`ConnectionState`]: a subscribed relay with an offline Hub is a
//! non-terminal `Offline` (no `code`) whose WebSocket, ping and reauth loops
//! stay alive until presence recovers.

use std::collections::HashMap;
use std::sync::atomic::{AtomicBool, AtomicU64, AtomicU8, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, Weak};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use prost::Message;
use tokio::sync::{broadcast, mpsc, oneshot, watch};
use tokio::task::JoinHandle;
use whalerein_proto::{EventEnvelope, HostRequest, HostResult, RequestStateNotice};

mod path;

pub(crate) use path::{DataPath, DataPathEvent, PathTag, RelayAnchorPath};

use crate::access::{
    AccessError, AccessErrorKind, DeliveryClass, DeviceWsClient, PublisherSlot, QueryReply,
    Recycle, RequestLaneClient, RequestLaneSlot, WsConnectionEvent, WsSettings,
};
use crate::api::{Cancellation, CoreError, CoreResult};
use crate::diagnostics::journal::Diagnostics;
use crate::observation::bench::{event_frame_identity, BenchContext, BenchEvent, TokenDomain};
use crate::runtime::{ConnectionState, Runtime};

/// Bounded bytes one observer may queue for live previews.
const LIVE_QUEUE_CAP: usize = 256 * 1024;

/// How long one attempt waits for a query reply before the generation is
/// considered dead. The budget starts after the request is published, never
/// while waiting for the connection to become ready.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum QueryPolicy {
    /// Ordinary read: apply the reply budget and retire the generation when a
    /// full budget is missed.
    Read { attempt_budget: Duration },
    /// The caller owns the timeout: `WaitSession` uses its wait deadline and the
    /// Noise handshake is bounded by `ensure_channel`. Never retire here.
    CallerDeadline,
}

/// The authoritative connectivity of one Host.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct ConnectionSnapshot {
    pub host_id: String,
    pub state: ConnectionState,
    /// Present only for a terminal state so a caller can report the real
    /// reason instead of guessing "offline".
    pub code: Option<String>,
    pub since_unix_ms: u64,
}

impl ConnectionSnapshot {
    fn new(host_id: &str, state: ConnectionState) -> Self {
        Self {
            host_id: host_id.to_owned(),
            state,
            code: None,
            since_unix_ms: epoch_ms(),
        }
    }

    fn terminal(host_id: &str, code: &str) -> Self {
        Self {
            host_id: host_id.to_owned(),
            state: ConnectionState::Offline,
            code: Some(code.to_owned()),
            since_unix_ms: epoch_ms(),
        }
    }
}

fn epoch_ms() -> u64 {
    SystemTime::now()
        .duration_since(UNIX_EPOCH)
        .map(|elapsed| elapsed.as_millis() as u64)
        .unwrap_or(0)
}

/// Remaining caller deadline, or `None` once the absolute expiry has passed.
fn remaining_until(expires_at_unix_ms: i64) -> Option<Duration> {
    let remaining_ms = expires_at_unix_ms.saturating_sub(crate::util::now_unix_ms());
    (remaining_ms > 0).then(|| Duration::from_millis(remaining_ms as u64))
}

pub(crate) type RouteRefreshFn = Arc<
    dyn Fn() -> std::pin::Pin<Box<dyn std::future::Future<Output = bool> + Send>> + Send + Sync,
>;

/// Inputs a connection needs. Owned data only: a connection never holds the
/// `Core` that owns the registry, so the two cannot keep each other alive.
pub(crate) struct ConnectionInput {
    pub host_id: String,
    pub device_id: String,
    pub settings: WsSettings,
    pub token: String,
    /// Asynchronous permit source for proactive renewal and in-band
    /// reauthentication. Present for managed Cloud sessions; absent for
    /// standalone device tokens.
    pub permit_refresh: Option<crate::access::ws::PermitRefreshFn>,
    /// Server-issued expiry (Unix seconds) of the initial permit. Enables the
    /// proactive renewal schedule.
    pub permit_expires_at: Option<u64>,
    /// Best-effort async route check invoked on disconnect for Cloud sessions.
    /// Returns `true` if the Host migrated to a new Access node and this stale
    /// connection should stop so the caller reconnects to the updated route.
    pub route_refresh: Option<RouteRefreshFn>,
    /// Invoked when Access reports the bound Hub offline. The Hub lost its
    /// in-memory channel registry, so the Client must drop its end-to-end
    /// channel and any staged authority before reconnecting.
    pub hub_lost: Option<Arc<dyn Fn() + Send + Sync>>,
    pub cloud_session: Option<String>,
    pub runtime: Arc<Runtime>,
    pub diagnostics: Arc<Diagnostics>,
    pub queue_bytes: usize,
}

/// One attached observer. The transport pushes frames into `control` and
/// `live`; dropping the subscription detaches it without touching the
/// connection.
/// An attached observer split into its receiver halves plus a detach guard.
pub(crate) struct SubscriptionParts {
    pub control: mpsc::Receiver<QueuedEvent>,
    pub live: mpsc::Receiver<QueuedEvent>,
    pub interrupted: Arc<AtomicBool>,
    pub overflow: Arc<AtomicBool>,
    pub live_overflow: Arc<AtomicBool>,
    pub error: Arc<Mutex<Option<CoreError>>>,
    pub queued: Arc<AtomicUsize>,
    pub live_queued: Arc<AtomicUsize>,
    pub depth: Arc<AtomicUsize>,
    pub live_depth: Arc<AtomicUsize>,
}

pub(crate) struct SubscriptionGuard {
    subscriber_id: u64,
    subscribers: Arc<Mutex<Vec<Subscriber>>>,
}

impl Drop for SubscriptionGuard {
    fn drop(&mut self) {
        self.subscribers
            .lock()
            .expect("connection subscribers")
            .retain(|entry| entry.id != self.subscriber_id);
    }
}

/// One authenticated frame waiting in an observer's local queue.
pub(crate) struct QueuedEvent {
    pub class: DeliveryClass,
    pub envelope: EventEnvelope,
    /// Boundary reading taken before the queue insert. Zero when capture is
    /// disabled; wait time is then unavailable rather than invented.
    pub enqueued_ns: u64,
}

struct Subscriber {
    id: u64,
    control: mpsc::Sender<QueuedEvent>,
    live: mpsc::Sender<QueuedEvent>,
    interrupted: Arc<AtomicBool>,
    overflow: Arc<AtomicBool>,
    live_overflow: Arc<AtomicBool>,
    error: Arc<Mutex<Option<CoreError>>>,
    queued: Arc<AtomicUsize>,
    live_queued: Arc<AtomicUsize>,
    depth: Arc<AtomicUsize>,
    live_depth: Arc<AtomicUsize>,
    control_budget: usize,
    live_budget: usize,
}

/// One query waiter. It is keyed by request identity inside a specific
/// connection generation; a reply from another generation, device or Host can
/// never complete it.
struct QueryWaiter {
    host_id: String,
    device_id: String,
    generation: u64,
    request_id: String,
    channel_id: String,
    expires_at_unix_ms: i64,
    /// Path this request was published on. Replies and path closures may only
    /// complete their own path's waiters.
    path: PathTag,
    sender: oneshot::Sender<CoreResult<HostResult>>,
}

// Also unregister when an outer deadline or a dropped caller cancels the future.
struct QueryRegistration<'a> {
    waiters: &'a QueryWaiters,
    id: u64,
}

impl Drop for QueryRegistration<'_> {
    fn drop(&mut self) {
        self.waiters
            .entries
            .lock()
            .expect("query waiters")
            .remove(&self.id);
    }
}

/// Per-connection-generation registry of pending query replies.
#[derive(Default)]
struct QueryWaiters {
    next_id: AtomicU64,
    entries: Mutex<HashMap<u64, QueryWaiter>>,
}

impl QueryWaiters {
    fn register(
        &self,
        host_id: &str,
        device_id: &str,
        generation: u64,
        request: &HostRequest,
        path: PathTag,
    ) -> (
        QueryRegistration<'_>,
        oneshot::Receiver<CoreResult<HostResult>>,
    ) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = oneshot::channel();
        self.entries.lock().expect("query waiters").insert(
            id,
            QueryWaiter {
                host_id: host_id.to_owned(),
                device_id: device_id.to_owned(),
                generation,
                request_id: request.request_id.clone(),
                channel_id: request.channel_id.clone(),
                expires_at_unix_ms: request.expires_at_unix_ms,
                path,
                sender,
            },
        );
        (QueryRegistration { waiters: self, id }, receiver)
    }

    /// Complete the exact waiter. A reply only completes a waiter from the
    /// same connection generation with the same Host, device, request and
    /// channel identity. Returns whether a waiter was completed.
    fn dispatch(&self, reply: &QueryReply) -> bool {
        let result = &reply.result;
        let waiter = {
            let mut entries = self.entries.lock().expect("query waiters");
            let found = entries.iter().find_map(|(id, waiter)| {
                (waiter.path == PathTag::Relay
                    && waiter.generation == reply.connection_generation
                    && waiter.host_id == result.host_id
                    && waiter.device_id == result.device_id
                    && waiter.request_id == result.request_id
                    && waiter.channel_id == result.channel_id)
                    .then_some(*id)
            });
            found.and_then(|id| entries.remove(&id))
        };
        let Some(waiter) = waiter else {
            return false;
        };
        if crate::util::now_unix_ms() > waiter.expires_at_unix_ms {
            let _ = waiter.sender.send(Err(CoreError::Timeout));
            return true;
        }
        let _ = waiter.sender.send(Ok(reply.result.clone()));
        true
    }

    /// Complete the exact direct-path waiter.
    ///
    /// A direct path is attached to one relay anchor generation and is detached
    /// before any newer generation installs its own path, so the request
    /// identity alone correlates the reply. A direct reply can never complete a
    /// relay waiter and vice versa.
    #[allow(dead_code)]
    fn dispatch_direct(&self, reply: &QueryReply) -> bool {
        let result = &reply.result;
        let waiter = {
            let mut entries = self.entries.lock().expect("query waiters");
            let found = entries.iter().find_map(|(id, waiter)| {
                (waiter.path == PathTag::Direct
                    && waiter.host_id == result.host_id
                    && waiter.device_id == result.device_id
                    && waiter.request_id == result.request_id
                    && waiter.channel_id == result.channel_id)
                    .then_some(*id)
            });
            found.and_then(|id| entries.remove(&id))
        };
        let Some(waiter) = waiter else {
            return false;
        };
        if crate::util::now_unix_ms() > waiter.expires_at_unix_ms {
            let _ = waiter.sender.send(Err(CoreError::Timeout));
            return true;
        }
        let _ = waiter.sender.send(Ok(reply.result.clone()));
        true
    }

    /// Fail every waiter, for example because the WebSocket session ended. Safe
    /// reads may reissue with their remaining caller deadline.
    fn fail_all(&self, failure: &impl Fn() -> CoreError) {
        let entries = std::mem::take(&mut *self.entries.lock().expect("query waiters"));
        for (_, waiter) in entries {
            let _ = waiter.sender.send(Err(failure()));
        }
    }

    /// Cancel only one path's waiters by dropping their senders so the awaiting
    /// direct attempt observes a closed channel and falls back to the relay
    /// within the caller's remaining deadline. A direct path that closed or was
    /// replaced must never disturb in-flight relay reads or recycle the anchor.
    fn drop_tagged(&self, tag: PathTag) {
        let mut entries = self.entries.lock().expect("query waiters");
        entries.retain(|_, waiter| waiter.path != tag);
    }

    /// Fail only waiters bound to a superseded connection generation.
    fn fail_before(&self, generation: u64) {
        let mut entries = self.entries.lock().expect("query waiters");
        let stale: Vec<u64> = entries
            .iter()
            .filter(|(_, waiter)| waiter.generation < generation)
            .map(|(id, _)| *id)
            .collect();
        for id in stale {
            if let Some(waiter) = entries.remove(&id) {
                let _ = waiter.sender.send(Err(CoreError::Unavailable(
                    "device connection was replaced".into(),
                )));
            }
        }
    }
}

/// A signal delivered to one command-notice waiter.
#[derive(Debug)]
pub(crate) enum NoticeEvent {
    /// A matching result notice. It is a hint; the authoritative read decides.
    Notice(Box<RequestStateNotice>),
    /// The shared connection completed a (re)subscribe.
    Reconnected,
}

struct NoticeWaiter {
    id: u64,
    host_id: String,
    device_id: String,
    request_id: String,
    command_id: String,
    sender: mpsc::Sender<NoticeEvent>,
}

/// Command notices routed by exact request identity through the shared owner.
/// Dropping the guard removes only this waiter; sibling waits are unaffected.
#[derive(Default)]
struct NoticeWaiters {
    next_id: AtomicU64,
    entries: Mutex<Vec<NoticeWaiter>>,
}

pub(crate) struct NoticeGuard {
    id: u64,
    waiters: Arc<NoticeWaiters>,
}

#[cfg(test)]
pub(crate) fn test_notice_guard() -> NoticeGuard {
    let waiters = Arc::new(NoticeWaiters::default());
    let id = waiters.next_id.fetch_add(1, Ordering::SeqCst);
    NoticeGuard { id, waiters }
}

impl Drop for NoticeGuard {
    fn drop(&mut self) {
        self.waiters
            .entries
            .lock()
            .expect("notice waiters")
            .retain(|waiter| waiter.id != self.id);
    }
}

impl NoticeWaiters {
    fn register(
        self: &Arc<Self>,
        host_id: &str,
        device_id: &str,
        request_id: &str,
        command_id: &str,
    ) -> (mpsc::Receiver<NoticeEvent>, NoticeGuard) {
        let id = self.next_id.fetch_add(1, Ordering::SeqCst);
        let (sender, receiver) = mpsc::channel(16);
        self.entries
            .lock()
            .expect("notice waiters")
            .push(NoticeWaiter {
                id,
                host_id: host_id.to_owned(),
                device_id: device_id.to_owned(),
                request_id: request_id.to_owned(),
                command_id: command_id.to_owned(),
                sender,
            });
        (
            receiver,
            NoticeGuard {
                id,
                waiters: self.clone(),
            },
        )
    }

    fn dispatch(&self, notice: &RequestStateNotice) {
        let entries = self.entries.lock().expect("notice waiters");
        let mut blocked = Vec::new();
        for waiter in entries.iter() {
            if waiter.request_id == notice.request_id
                && waiter.host_id == notice.host_id
                && waiter.device_id == notice.device_id
                && waiter.command_id == notice.command_id
                && waiter
                    .sender
                    .try_send(NoticeEvent::Notice(Box::new(notice.clone())))
                    .is_err()
            {
                // A full or closed queue drops only this notice; the waiter
                // stays installed and its reserved final read still decides.
                blocked.push(waiter.id);
            }
        }
        drop(entries);
        let _ = blocked;
    }

    fn reconnected(&self) {
        let entries = self.entries.lock().expect("notice waiters");
        for waiter in entries.iter() {
            let _ = waiter.sender.try_send(NoticeEvent::Reconnected);
        }
    }
}

/// Hub presence as last reported on the per-Host Access presence channel.
///
/// This is the authority for "is the Hub running", independent of the relay
/// subscription state. `Unknown` is the conservative default: an Access node
/// that predates the presence feed never reports one, and relay reachability is
/// then the only signal.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum HubPresence {
    Unknown,
    Online,
    Offline,
}

impl HubPresence {
    fn as_u8(self) -> u8 {
        match self {
            Self::Unknown => 0,
            Self::Online => 1,
            Self::Offline => 2,
        }
    }

    fn from_u8(value: u8) -> Self {
        match value {
            1 => Self::Online,
            2 => Self::Offline,
            _ => Self::Unknown,
        }
    }
}

/// The currently attached direct data path and the task forwarding its inbound
/// stream. One mutex guards both so attach/detach is a single atomic swap and a
/// late event from a replaced path can never be mistaken for the replacement.
// Phase 1 ships this seam without a production attach point; `cfg(test)` and
// the Phase 2 transport exercise it.
#[allow(dead_code)]
#[derive(Default)]
struct DirectState {
    next_id: u64,
    slot: Option<DirectPathSlot>,
    forwarder: Option<JoinHandle<()>>,
}

#[allow(dead_code)]
struct DirectPathSlot {
    /// Attach identity. A late failure from a replaced path must not detach its
    /// replacement.
    id: u64,
    /// Relay anchor generation this path is attached to. The anchor advance
    /// invalidates it before a newer generation can attach.
    generation: u64,
    path: Arc<dyn DataPath>,
}

/// One resolved direct path selection. The attach id fences late detach
/// requests so a failing old path cannot close a newer replacement.
struct CurrentDirectPath {
    id: u64,
    path: Arc<dyn DataPath>,
}

/// Outcome of one direct-path query attempt.
enum DirectAttempt {
    /// The attempt reached a definitive outcome (including cancellation and
    /// timeout); the caller must not retry on the relay.
    Answered(Box<CoreResult<HostResult>>),
    /// The path failed locally; the same request should be retried on the relay
    /// within the caller's remaining deadline.
    Fallback,
}

impl DirectAttempt {
    fn answered(result: CoreResult<HostResult>) -> Self {
        Self::Answered(Box::new(result))
    }
}

/// Desensitized detach reason for a direct publication fault.
fn direct_failure_reason(error: &AccessError) -> &'static str {
    match error.kind {
        AccessErrorKind::WaitTimeout => "reply_timeout",
        _ => "transport_error",
    }
}

/// The live device connection. Cheap to clone and shared by every holder.
pub(crate) struct HostConnection {
    host_id: String,
    device_id: String,
    runtime: Arc<Runtime>,
    changes: watch::Sender<ConnectionSnapshot>,
    global: broadcast::Sender<ConnectionSnapshot>,
    catalog_changes: broadcast::Sender<(String, u64)>,
    subscribers: Arc<Mutex<Vec<Subscriber>>>,
    stop: AtomicBool,
    task: Mutex<Option<JoinHandle<()>>>,
    running: AtomicBool,
    queue_bytes: usize,
    /// WebSocket connection generation. Advances on every reconnect and fences
    /// waiters created under an older session.
    generation: AtomicU64,
    queries: QueryWaiters,
    notices: Arc<NoticeWaiters>,
    publisher: Arc<PublisherSlot>,
    request_lane: Arc<RequestLaneSlot>,
    bench: Arc<BenchContext>,
    diagnostics: Arc<Diagnostics>,
    /// Requested retirement generation; the WS loop reacts only when its
    /// own generation is covered.
    recycle_tx: watch::Sender<Recycle>,
    /// Serializes "is this still the current connected generation?" with the
    /// transition that advances the generation on reconnect.
    recycle_gate: Mutex<()>,
    /// The relay acknowledged its subscriptions. False while connecting,
    /// reconnecting, stopped or terminated.
    relay_ready: AtomicBool,
    /// Hub presence last reported on Access `presence/{host_id}`. Encoded as a
    /// [`HubPresence`] discriminant so a presence frame and the reconnect path
    /// never need one lock.
    hub_presence: AtomicU8,
    /// Optional direct data path attached to the current anchor generation.
    /// Production Phase 1 never installs one; tests and Phase 2 do.
    direct: Mutex<DirectState>,
    /// Capability and fallback handle for the relay anchor data path.
    #[allow(dead_code)]
    relay_anchor: Arc<RelayAnchorPath>,
}

impl HostConnection {
    #[cfg(test)]
    fn start(input: ConnectionInput, global: broadcast::Sender<ConnectionSnapshot>) -> Arc<Self> {
        Self::start_with_catalog(input, global, broadcast::channel(8).0)
    }

    fn start_with_catalog(
        input: ConnectionInput,
        global: broadcast::Sender<ConnectionSnapshot>,
        catalog_changes: broadcast::Sender<(String, u64)>,
    ) -> Arc<Self> {
        let initial = ConnectionSnapshot::new(&input.host_id, ConnectionState::Connecting);
        let (changes, _) = watch::channel(initial);
        let (recycle_tx, recycle_rx) = watch::channel(Recycle::default());
        let publisher = Arc::new(PublisherSlot::default());
        let relay_anchor = Arc::new(RelayAnchorPath::new(
            Arc::clone(&publisher),
            &input.settings.budget,
        ));
        let connection = Arc::new(Self {
            host_id: input.host_id.clone(),
            device_id: input.device_id.clone(),
            runtime: input.runtime.clone(),
            changes,
            global,
            catalog_changes,
            subscribers: Arc::new(Mutex::new(Vec::new())),
            stop: AtomicBool::new(false),
            task: Mutex::new(None),
            running: AtomicBool::new(true),
            queue_bytes: input.queue_bytes,
            generation: AtomicU64::new(0),
            queries: QueryWaiters::default(),
            notices: Arc::new(NoticeWaiters::default()),
            publisher: Arc::clone(&publisher),
            request_lane: Arc::new(RequestLaneSlot::default()),
            bench: input.diagnostics.bench().clone(),
            diagnostics: input.diagnostics.clone(),
            recycle_tx,
            recycle_gate: Mutex::new(()),
            relay_ready: AtomicBool::new(false),
            hub_presence: AtomicU8::new(HubPresence::Unknown.as_u8()),
            direct: Mutex::new(DirectState::default()),
            relay_anchor,
        });
        connection.set_state(ConnectionState::Connecting);
        let owner = Arc::downgrade(&connection);
        let request_lane = connection.request_lane.clone();
        *connection.task.lock().expect("connection task") = Some(tokio::spawn(Self::run(
            owner,
            input,
            publisher,
            request_lane,
            recycle_rx,
        )));
        connection
    }

    pub(crate) fn subscribe_state(&self) -> watch::Receiver<ConnectionSnapshot> {
        self.changes.subscribe()
    }

    pub(crate) fn snapshot(&self) -> ConnectionSnapshot {
        self.changes.borrow().clone()
    }

    pub(crate) fn is_running(&self) -> bool {
        self.running.load(Ordering::SeqCst)
    }

    /// Live durable request-lane handle for this connection, when running.
    pub(crate) fn request_lane(&self) -> Option<RequestLaneClient> {
        self.request_lane.get()
    }

    /// Wait for a ready request lane, bounded by `deadline`. A stopped or
    /// terminal connection fails fast; a reconnect waits for the next
    /// subscribed generation instead of using the retired lane.
    ///
    /// A relay-subscribed connection whose Hub is offline keeps its request
    /// lane: the lane is served by Access, which owns the durable receipt/state
    /// rows and keeps accepting submissions, retrying them to the Hub later. An
    /// already-published command must therefore keep polling through a Hub
    /// outage instead of failing as if the transport were gone.
    pub(crate) async fn wait_request_lane(
        &self,
        deadline: tokio::time::Instant,
    ) -> Result<RequestLaneClient, AccessError> {
        let mut changes = self.subscribe_state();
        loop {
            let snapshot = changes.borrow_and_update().clone();
            let state = snapshot.state;
            if state == ConnectionState::Connected
                || (state == ConnectionState::Offline && snapshot.code.is_none())
            {
                if let Some(lane) = self.request_lane.get().filter(RequestLaneClient::is_ready) {
                    return Ok(lane);
                }
            } else if matches!(
                state,
                ConnectionState::Offline | ConnectionState::Disconnected | ConnectionState::Revoked
            ) {
                return Err(terminal_lane_error(snapshot.code.as_deref()));
            }
            let remaining = deadline.saturating_duration_since(tokio::time::Instant::now());
            if remaining.is_zero() {
                return Err(AccessError::wait_timeout(
                    "the host request lane did not reconnect in time",
                ));
            }
            match tokio::time::timeout(remaining, changes.changed()).await {
                Ok(Ok(())) => {}
                Ok(Err(_)) => {
                    return Err(terminal_lane_error(self.snapshot().code.as_deref()));
                }
                Err(_) => {
                    return Err(AccessError::wait_timeout(
                        "the host request lane did not reconnect in time",
                    ))
                }
            }
        }
    }

    pub(crate) fn host_id(&self) -> &str {
        &self.host_id
    }

    pub(crate) fn device_id(&self) -> &str {
        &self.device_id
    }

    /// The current WebSocket session generation. Zero means no session yet.
    pub(crate) fn generation(&self) -> u64 {
        self.generation.load(Ordering::SeqCst)
    }

    pub(crate) fn is_connected(&self) -> bool {
        self.snapshot().state == ConnectionState::Connected
    }

    /// Publish one query-lane request and wait for its correlated reply.
    ///
    /// The waiter is registered before publication; the shared owner validates
    /// the reply identity and the original application deadline. A connection
    /// replacement fails the waiter with a retryable transport error so safe
    /// reads can reissue with the remaining caller deadline. A reply budget
    /// only starts after publication; waiting for the connection to become
    /// ready is charged to the caller's operation deadline.
    pub(crate) async fn query(
        &self,
        request: &HostRequest,
        cancellation: &Cancellation,
        policy: QueryPolicy,
    ) -> CoreResult<HostResult> {
        self.query_with_generation(request, cancellation, policy)
            .await
            .map(|(result, _)| result)
    }

    /// Publish one query-lane request and return both its correlated reply and
    /// the WebSocket connection generation (`> 0`) that carried it.
    pub(crate) async fn query_with_generation(
        &self,
        request: &HostRequest,
        cancellation: &Cancellation,
        policy: QueryPolicy,
    ) -> CoreResult<(HostResult, u64)> {
        if request.host_id != self.host_id || request.device_id != self.device_id {
            return Err(CoreError::InvalidInput(
                "query identity does not match this host connection".into(),
            ));
        }
        let Some(remaining) = remaining_until(request.expires_at_unix_ms) else {
            return Err(CoreError::Timeout);
        };
        let ready = tokio::select! {
            result = self.wait_ready(cancellation) => result,
            _ = cancellation.cancelled() => Err(CoreError::Cancelled),
            _ = tokio::time::sleep(remaining) => Err(CoreError::Timeout),
        };
        ready?;
        if remaining_until(request.expires_at_unix_ms).is_none() {
            return Err(CoreError::Timeout);
        }
        // Only an ordinary read may leave the anchor. `HANDSHAKE` and every
        // non-query kind stay on the relay path unconditionally: their reply
        // correlates through the Access waiter and the SIGMA-I channel.
        let ordinary_query = whalerein_proto::RequestKind::try_from(request.kind)
            == Ok(whalerein_proto::RequestKind::Query);
        if ordinary_query {
            if let Some(slot) = self.current_direct_path() {
                let generation = self.generation();
                match self
                    .query_via_direct(&slot, request, cancellation, policy)
                    .await
                {
                    DirectAttempt::Answered(result) => return result.map(|r| (r, generation)),
                    DirectAttempt::Fallback => {}
                }
            }
        }
        self.query_via_relay(request, cancellation, policy).await
    }

    /// Largest inline payload the path that would carry an ordinary query
    /// currently accepts. The relay anchor keeps its existing transport budget;
    /// a direct path advertises its own bound. A sender that chooses between an
    /// inline body and a reference reads this capability instead of assuming
    /// every path shares the Access budget.
    #[allow(dead_code)]
    pub(crate) fn max_inline_bytes(&self) -> usize {
        self.current_direct_path().map_or_else(
            || self.relay_anchor.max_inline_bytes(),
            |slot| slot.path.max_inline_bytes(),
        )
    }

    #[cfg(test)]
    pub(crate) fn direct_path_attached(&self) -> bool {
        self.direct.lock().expect("direct path").slot.is_some()
    }

    /// The relay half of [`Self::query`], unchanged from the single-path
    /// implementation: waiter registration, publication, reply budget, and the
    /// anchor `recycle_for` semantics on retryable transport faults and full
    /// budget timeouts.
    async fn query_via_relay(
        &self,
        request: &HostRequest,
        cancellation: &Cancellation,
        policy: QueryPolicy,
    ) -> CoreResult<(HostResult, u64)> {
        let Some(remaining) = remaining_until(request.expires_at_unix_ms) else {
            return Err(CoreError::Timeout);
        };
        if remaining.is_zero() {
            return Err(CoreError::Timeout);
        }
        let publisher = self
            .publisher
            .get()
            .ok_or_else(|| CoreError::Unavailable("WebSocket query lane is not ready".into()))?;
        let generation = self.generation();
        if generation == 0 {
            return Err(CoreError::Unavailable(
                "WebSocket query lane is not ready".into(),
            ));
        }
        let (_registration, receiver) = self.queries.register(
            &self.host_id,
            &self.device_id,
            generation,
            request,
            PathTag::Relay,
        );
        if let Err(error) = publisher.publish(request).await {
            let retryable = error.is_retryable_transport();
            let error = CoreError::from(error);
            if retryable {
                self.recycle_for(generation, "transport_error");
            }
            return Err(error);
        }
        // Publication can consume part of the operation deadline; the reply
        // window can never extend past the caller's absolute expiry.
        let Some(remaining) = remaining_until(request.expires_at_unix_ms) else {
            return Err(CoreError::Timeout);
        };
        let (reply_wait, full_budget) = match policy {
            QueryPolicy::Read { attempt_budget } if remaining >= attempt_budget => {
                (attempt_budget, true)
            }
            QueryPolicy::Read { .. } | QueryPolicy::CallerDeadline => (remaining, false),
        };
        if reply_wait.is_zero() {
            return Err(CoreError::Timeout);
        }
        let result = tokio::select! {
            result = receiver => match result {
                Ok(result) => result,
                Err(_) => Err(CoreError::Unavailable("device connection was interrupted".into())),
            },
            _ = cancellation.cancelled() => Err(CoreError::Cancelled),
            _ = tokio::time::sleep(reply_wait) => {
                if full_budget {
                    self.recycle_for(generation, "reply_timeout");
                }
                Err(CoreError::Timeout)
            }
        };
        // The application deadline is authoritative even when the relay
        // delivered the reply late.
        match result {
            Ok(_) if remaining_until(request.expires_at_unix_ms).is_none() => {
                Err(CoreError::Timeout)
            }
            Ok(reply) => Ok((reply, generation)),
            Err(error) => Err(error),
        }
    }

    /// The direct half of [`Self::query`].
    ///
    /// A direct attempt may only fail *path-locally*: a publication fault, a
    /// closed path or a missed direct reply budget detaches the path and falls
    /// back to the relay within the caller's remaining deadline. It never calls
    /// [`Self::recycle_for`], never changes the connection snapshot and never
    /// interrupts a `watch`.
    async fn query_via_direct(
        &self,
        slot: &CurrentDirectPath,
        request: &HostRequest,
        cancellation: &Cancellation,
        policy: QueryPolicy,
    ) -> DirectAttempt {
        let Some(remaining) = remaining_until(request.expires_at_unix_ms) else {
            return DirectAttempt::answered(Err(CoreError::Timeout));
        };
        // Direct paths have no reference representation in Phase 1, so a body
        // the path cannot carry inline is sent on the relay exactly as before.
        if request.encoded_len() > slot.path.max_inline_bytes() {
            self.diagnostics
                .record_stage("core", "direct_path", "skipped", "inline_limit");
            return DirectAttempt::Fallback;
        }
        let generation = self.generation();
        if generation == 0 || !self.relay_ready.load(Ordering::SeqCst) {
            return DirectAttempt::Fallback;
        }
        let (_registration, receiver) = self.queries.register(
            &self.host_id,
            &self.device_id,
            generation,
            request,
            PathTag::Direct,
        );
        let deadline = u64::try_from(request.expires_at_unix_ms).unwrap_or(0);
        let publish = slot.path.publish_query(request.clone(), deadline);
        let published = tokio::select! {
            result = publish => result,
            _ = cancellation.cancelled() => {
                return DirectAttempt::answered(Err(CoreError::Cancelled));
            }
            _ = tokio::time::sleep(remaining) => {
                self.detach_direct_path_if(slot.id, "publish_timeout");
                return DirectAttempt::Fallback;
            }
        };
        if let Err(error) = published {
            self.detach_direct_path_if(slot.id, direct_failure_reason(&error));
            return DirectAttempt::Fallback;
        }
        let Some(remaining) = remaining_until(request.expires_at_unix_ms) else {
            return DirectAttempt::answered(Err(CoreError::Timeout));
        };
        let reply_wait = match policy {
            QueryPolicy::Read { attempt_budget } if remaining >= attempt_budget => attempt_budget,
            QueryPolicy::Read { .. } | QueryPolicy::CallerDeadline => remaining,
        };
        if reply_wait.is_zero() {
            self.detach_direct_path_if(slot.id, "reply_timeout");
            return DirectAttempt::Fallback;
        }
        let attempt = tokio::select! {
            result = receiver => match result {
                Ok(result) => DirectAttempt::answered(result),
                // The path closed or was replaced while the request was in
                // flight: retry it on the relay with the remaining deadline.
                Err(_) => DirectAttempt::Fallback,
            },
            _ = cancellation.cancelled() => {
                DirectAttempt::answered(Err(CoreError::Cancelled))
            }
            _ = tokio::time::sleep(reply_wait) => {
                self.detach_direct_path_if(slot.id, "reply_timeout");
                DirectAttempt::Fallback
            }
        };
        // The application deadline is authoritative even when the direct path
        // delivered the reply late.
        match attempt {
            DirectAttempt::Answered(result) => match *result {
                Ok(_) if remaining_until(request.expires_at_unix_ms).is_none() => {
                    DirectAttempt::answered(Err(CoreError::Timeout))
                }
                other => DirectAttempt::answered(other),
            },
            DirectAttempt::Fallback => DirectAttempt::Fallback,
        }
    }

    /// Register this exact command identity for shared-connection notices.
    /// Attach before submitting so a result published early is not lost.
    pub(crate) fn register_notice(
        &self,
        request_id: &str,
        command_id: &str,
    ) -> (mpsc::Receiver<NoticeEvent>, NoticeGuard, bool) {
        let ready = self.is_connected();
        let (receiver, guard) =
            self.notices
                .register(&self.host_id, &self.device_id, request_id, command_id);
        (receiver, guard, ready)
    }

    fn dispatch_reply(&self, reply: QueryReply) -> bool {
        let result = &reply.result;
        if result.host_id != self.host_id || result.device_id != self.device_id {
            return true;
        }
        if crate::access::transport::require_relay_epoch(result.relay_version).is_err() {
            return true;
        }
        // A WebSocket reply is scoped by its channel and generation; there is
        // no Access target stamp to compare.
        self.queries.dispatch(&reply);
        true
    }

    /// Validate and dispatch one reply received on the direct path. Identity
    /// checks match the relay path; correlation stays path-scoped so a direct
    /// reply can never complete a relay waiter.
    #[allow(dead_code)]
    fn dispatch_direct_reply(&self, reply: QueryReply) -> bool {
        let result = &reply.result;
        if result.host_id != self.host_id || result.device_id != self.device_id {
            return true;
        }
        if crate::access::transport::require_relay_epoch(result.relay_version).is_err() {
            return true;
        }
        self.queries.dispatch_direct(&reply);
        true
    }

    /// Attach an optional direct data path to the current anchor generation.
    ///
    /// `events` is the path's inbound stream; the connection forwards it through
    /// the same dispatch point as relay frames. A path is attached only after
    /// the anchor is subscribed, and it is detached automatically on the next
    /// anchor generation, on a terminal anchor state and on stop.
    #[allow(dead_code)]
    pub(crate) fn attach_direct_path(
        self: &Arc<Self>,
        path: Arc<dyn DataPath>,
        events: mpsc::Receiver<DataPathEvent>,
    ) -> CoreResult<()> {
        let _gate = self.recycle_gate.lock().expect("recycle gate");
        if self.stop.load(Ordering::SeqCst)
            || self.snapshot().state != ConnectionState::Connected
            || !self.relay_ready.load(Ordering::SeqCst)
            || self.generation() == 0
        {
            path.close();
            return Err(CoreError::Unavailable(
                "a direct data path needs a subscribed relay anchor".into(),
            ));
        }
        let generation = self.generation();
        let owner = Arc::downgrade(self);
        let kind = path.kind();
        let (previous, previous_task) = {
            let mut direct = self.direct.lock().expect("direct path");
            let id = direct.next_id.wrapping_add(1).max(1);
            direct.next_id = id;
            let previous = direct.slot.replace(DirectPathSlot {
                id,
                generation,
                path: Arc::clone(&path),
            });
            let previous_task = direct.forwarder.take();
            direct.forwarder = Some(tokio::spawn(Self::run_direct_forwarder(owner, id, events)));
            (previous, previous_task)
        };
        if let Some(previous) = previous {
            previous.path.close();
        }
        if let Some(task) = previous_task {
            task.abort();
        }
        self.queries.drop_tagged(PathTag::Direct);
        self.diagnostics
            .record_stage("core", "direct_path", "attached", kind);
        Ok(())
    }

    /// Detach and close the current direct path. The anchor state, other
    /// waiters and the connection snapshot are untouched.
    fn detach_direct_path(&self, reason: &'static str) {
        let (slot, task) = {
            let mut direct = self.direct.lock().expect("direct path");
            (direct.slot.take(), direct.forwarder.take())
        };
        self.finish_direct_detach(slot, task, reason);
    }

    /// Detach only when `id` is still the current attach. A late failure from a
    /// replaced path must never remove its replacement.
    fn detach_direct_path_if(&self, id: u64, reason: &'static str) {
        let (slot, task) = {
            let mut direct = self.direct.lock().expect("direct path");
            if direct.slot.as_ref().is_none_or(|slot| slot.id != id) {
                return;
            }
            (direct.slot.take(), direct.forwarder.take())
        };
        self.finish_direct_detach(slot, task, reason);
    }

    fn finish_direct_detach(
        &self,
        slot: Option<DirectPathSlot>,
        task: Option<JoinHandle<()>>,
        reason: &'static str,
    ) {
        if let Some(slot) = slot {
            slot.path.close();
            self.queries.drop_tagged(PathTag::Direct);
            self.diagnostics
                .record_stage("core", "direct_path", "detached", reason);
        }
        if let Some(task) = task {
            task.abort();
        }
    }

    /// The currently attached, usable direct path. An unusable path is detached
    /// before it can be selected.
    fn current_direct_path(&self) -> Option<CurrentDirectPath> {
        let (id, path) = {
            let direct = self.direct.lock().expect("direct path");
            let slot = direct.slot.as_ref()?;
            (slot.id, Arc::clone(&slot.path))
        };
        if !path.is_usable() {
            self.detach_direct_path_if(id, "unusable");
            return None;
        }
        Some(CurrentDirectPath { id, path })
    }

    #[allow(dead_code)]
    fn is_current_direct_slot(&self, id: u64) -> bool {
        self.direct
            .lock()
            .expect("direct path")
            .slot
            .as_ref()
            .is_some_and(|slot| slot.id == id)
    }

    /// Merge one direct-path item into the connection's single dispatch point.
    #[allow(dead_code)]
    fn dispatch_direct_event(&self, event: DataPathEvent) {
        match event {
            DataPathEvent::Event(envelope) => self.fan_out(DeliveryClass::Control, &envelope),
            DataPathEvent::Live(envelope) => self.fan_out(DeliveryClass::Live, &envelope),
            DataPathEvent::QueryReply(reply) => {
                self.dispatch_direct_reply(reply);
            }
            DataPathEvent::Closed => {}
        }
    }

    /// Forward a direct path's inbound stream until it closes, is replaced or
    /// the connection stops. Nothing here may recycle the anchor.
    #[allow(dead_code)]
    async fn run_direct_forwarder(
        owner: Weak<Self>,
        id: u64,
        mut events: mpsc::Receiver<DataPathEvent>,
    ) {
        while let Some(event) = events.recv().await {
            if matches!(event, DataPathEvent::Closed) {
                break;
            }
            let delivered = Self::while_active(&owner, |owner| {
                if owner.is_current_direct_slot(id) {
                    owner.dispatch_direct_event(event);
                    true
                } else {
                    false
                }
            });
            if delivered.is_none_or(|delivered| !delivered) {
                break;
            }
        }
        Self::while_active(&owner, |owner| owner.detach_direct_path_if(id, "closed"));
    }

    fn update(&self, next: ConnectionSnapshot) {
        self.changes.send_replace(next.clone());
        let _ = self.global.send(next);
    }

    /// Publish one lifecycle transition the runtime accepted.
    ///
    /// The runtime transition table is authoritative: a refused transition (an
    /// explicit stop or a revocation) is never published as if it happened, so
    /// the watch snapshot cannot disagree with the runtime.
    fn set_state(&self, state: ConnectionState) {
        if self.runtime.set_state(&self.host_id, state).is_err() {
            return;
        }
        self.update(ConnectionSnapshot::new(&self.host_id, state));
    }

    /// Publish a state that ends this handle for observers even when the runtime
    /// already holds a terminal state (a revocation keeps `Revoked`): a stopped
    /// connection must never keep presenting itself as live.
    fn publish_end_state(&self, state: ConnectionState) {
        let _ = self.runtime.set_state(&self.host_id, state);
        self.update(ConnectionSnapshot::new(&self.host_id, state));
    }

    fn hub_presence(&self) -> HubPresence {
        HubPresence::from_u8(self.hub_presence.load(Ordering::SeqCst))
    }

    fn note_hub_presence(&self, online: bool) {
        let presence = if online {
            HubPresence::Online
        } else {
            HubPresence::Offline
        };
        self.hub_presence.store(presence.as_u8(), Ordering::SeqCst);
    }

    /// Forget both internal facts. Called when the WebSocket session ends so the
    /// next generation starts from `Unknown` instead of inheriting the previous
    /// Hub's presence.
    fn reset_connection_facts(&self) {
        self.relay_ready.store(false, Ordering::SeqCst);
        self.hub_presence
            .store(HubPresence::Unknown.as_u8(), Ordering::SeqCst);
    }

    /// Project the two internal facts onto the public [`ConnectionState`],
    /// without any FFI change.
    ///
    /// Relay ready plus Hub offline projects a non-terminal `Offline` with no
    /// `code`; relay ready plus Hub online (or `Unknown` on an older Access
    /// node) projects `Connected`. Before the relay subscribes the existing
    /// `Connecting`/`Reconnecting` state stands.
    fn project_connection_state(&self) {
        if !self.relay_ready.load(Ordering::SeqCst) {
            return;
        }
        let projected = if self.hub_presence() == HubPresence::Offline {
            ConnectionState::Offline
        } else {
            ConnectionState::Connected
        };
        self.set_state(projected);
    }

    /// Wait for the transport to become usable. A terminal state fails with
    /// the recorded reason instead of pretending a transient outage.
    pub(crate) async fn wait_ready(&self, cancellation: &Cancellation) -> CoreResult<()> {
        let mut changes = self.subscribe_state();
        loop {
            let snapshot = changes.borrow_and_update().clone();
            match snapshot.state {
                ConnectionState::Connected => return Ok(()),
                // A projected `Offline` without a terminal code is the Hub being
                // down while the relay stays subscribed: fail fast with the Hub
                // outcome instead of waiting out the caller's deadline.
                ConnectionState::Offline if snapshot.code.is_none() => {
                    return Err(CoreError::HostOffline);
                }
                ConnectionState::Offline | ConnectionState::Disconnected => {
                    return Err(terminal_error(snapshot.code.as_deref()));
                }
                _ => {}
            }
            tokio::select! {
                _ = cancellation.cancelled() => return Err(CoreError::Cancelled),
                changed = changes.changed() => {
                    if changed.is_err() {
                        return Err(terminal_error(None));
                    }
                }
            }
        }
    }

    pub(crate) fn control_queue_bytes(&self) -> usize {
        self.queue_bytes
    }

    /// Attach one observer to the shared transport. The guard detaches it when
    /// dropped; the connection keeps running.
    pub(crate) fn subscribe(&self) -> (SubscriptionParts, SubscriptionGuard) {
        static NEXT_SUBSCRIBER: AtomicUsize = AtomicUsize::new(1);
        let id = NEXT_SUBSCRIBER.fetch_add(1, Ordering::SeqCst) as u64;
        let control_budget = self.queue_bytes;
        let live_budget = control_budget.min(LIVE_QUEUE_CAP);
        let (control_tx, control) = mpsc::channel(1024);
        let (live_tx, live) = mpsc::channel(1024);
        let interrupted = Arc::new(AtomicBool::new(false));
        let overflow = Arc::new(AtomicBool::new(false));
        let live_overflow = Arc::new(AtomicBool::new(false));
        let error = Arc::new(Mutex::new(None));
        let queued = Arc::new(AtomicUsize::new(0));
        let live_queued = Arc::new(AtomicUsize::new(0));
        let depth = Arc::new(AtomicUsize::new(0));
        let live_depth = Arc::new(AtomicUsize::new(0));
        self.subscribers
            .lock()
            .expect("connection subscribers")
            .push(Subscriber {
                id,
                control: control_tx,
                live: live_tx,
                interrupted: interrupted.clone(),
                overflow: overflow.clone(),
                live_overflow: live_overflow.clone(),
                error: error.clone(),
                queued: queued.clone(),
                live_queued: live_queued.clone(),
                depth: depth.clone(),
                live_depth: live_depth.clone(),
                control_budget,
                live_budget,
            });
        (
            SubscriptionParts {
                control,
                live,
                interrupted,
                overflow,
                live_overflow,
                error,
                queued,
                live_queued,
                depth,
                live_depth,
            },
            SubscriptionGuard {
                subscriber_id: id,
                subscribers: self.subscribers.clone(),
            },
        )
    }

    fn interrupt_subscribers(&self, failure: impl Fn() -> CoreError) {
        self.queries.fail_all(&failure);
        let subscribers = self.subscribers.lock().expect("connection subscribers");
        for subscriber in subscribers.iter() {
            *subscriber.error.lock().expect("subscriber error") = Some(failure());
            subscriber.interrupted.store(true, Ordering::SeqCst);
        }
    }

    /// Deliver one frame to every observer. A full queue marks only that
    /// observer; the transport keeps running. In trace mode the accepted or
    /// rejected local enqueue is stamped with the subscriber's queue pressure.
    fn fan_out(&self, class: DeliveryClass, envelope: &EventEnvelope) {
        // Catalog invalidation is classified by the explicit Control-envelope
        // marker. `trace_id` is diagnostic correlation and is never inspected
        // for routing; a pre-marker event without the marker is ordinary
        // control traffic, not catalog changed.
        if class == DeliveryClass::Control && envelope.catalog_changed {
            if let Some(channel) = self.runtime.channel(&self.host_id) {
                if let Ok(crate::sync::OpenedEvent::CatalogChanged(changed)) =
                    crate::sync::open_event(&channel, envelope)
                {
                    let _ = self
                        .catalog_changes
                        .send((self.host_id.clone(), changed.version));
                }
            }
            return;
        }
        let bytes = envelope.encoded_len();
        let bench_enabled = self.bench.enabled();
        let frame = bench_enabled.then(|| {
            self.bench
                .token(TokenDomain::Frame, &event_frame_identity(envelope))
        });
        let enqueued_ns = if bench_enabled {
            self.bench.now_ns()
        } else {
            0
        };
        let subscribers = self.subscribers.lock().expect("connection subscribers");
        for subscriber in subscribers.iter() {
            let (sender, counter, depth, budget, overflow) = match class {
                DeliveryClass::Control => (
                    &subscriber.control,
                    &subscriber.queued,
                    &subscriber.depth,
                    subscriber.control_budget,
                    &subscriber.overflow,
                ),
                DeliveryClass::Live => (
                    &subscriber.live,
                    &subscriber.live_queued,
                    &subscriber.live_depth,
                    subscriber.live_budget,
                    &subscriber.live_overflow,
                ),
            };
            let rejected_reason = if counter.load(Ordering::SeqCst) + bytes > budget {
                overflow.store(true, Ordering::SeqCst);
                Some("byte_budget")
            } else {
                counter.fetch_add(bytes, Ordering::SeqCst);
                depth.fetch_add(1, Ordering::SeqCst);
                match sender.try_send(QueuedEvent {
                    class,
                    envelope: envelope.clone(),
                    enqueued_ns,
                }) {
                    Ok(()) => None,
                    Err(_) => {
                        counter.fetch_sub(bytes, Ordering::SeqCst);
                        depth.fetch_sub(1, Ordering::SeqCst);
                        overflow.store(true, Ordering::SeqCst);
                        Some("queue_full")
                    }
                }
            };
            if let (true, Some(frame)) = (bench_enabled, frame.as_ref()) {
                self.bench.emit(BenchEvent::CoreEnqueue {
                    frame: frame.clone(),
                    queue_depth: depth.load(Ordering::SeqCst) as u64,
                    queue_bytes: counter.load(Ordering::SeqCst) as u64,
                    accepted: rejected_reason.is_none(),
                    reason: rejected_reason.map(str::to_owned),
                    // The queued item is still a sealed envelope: no increment
                    // identity exists before decrypt, so none is invented.
                    stream: None,
                    block: None,
                    seq_start: None,
                    seq_end: None,
                    batch: None,
                });
            }
        }
    }

    /// Retire one live generation after a transport attempt missed its reply
    /// budget or failed on an already-acquired lane. Generation and state are
    /// checked under the same gate that advances generations, so a late fault
    /// report can never retire a newer session.
    #[cfg(test)]
    pub(crate) fn recycle_for_test(&self, generation: u64) {
        self.recycle_for(generation, "test_recycle");
    }

    fn recycle_for(&self, generation: u64, reason: &'static str) {
        let _gate = self.recycle_gate.lock().expect("recycle gate");
        if self.generation() != generation
            || self.snapshot().state != ConnectionState::Connected
            // Hub presence offline is not a relay defect: the WebSocket, ping
            // and reauth loops stay healthy and wait for presence to recover.
            || self.hub_presence() == HubPresence::Offline
        {
            return;
        }
        self.set_state(ConnectionState::Reconnecting);
        if let Some(lane) = self.request_lane.get() {
            lane.invalidate_generation();
        }
        self.publisher.clear();
        self.queries
            .fail_all(&|| CoreError::Unavailable("the host connection was recycled".into()));
        self.diagnostics
            .record_stage("core", "transport_recycle", "requested", reason);
        self.recycle_tx.send_replace(Recycle { generation, reason });
    }

    fn stop(&self) {
        let mut task = self.task.lock().expect("connection task");
        if self.stop.swap(true, Ordering::SeqCst) {
            return;
        }
        // A stopped anchor can never serve an attached direct path: close it
        // before the WebSocket loop unwinds so no stale channel or session key
        // survives the anchor.
        self.detach_direct_path("anchor_stopped");
        // The transport may be blocked in a WebSocket poll. Cancel the task
        // rather than waiting for a poll or keepalive to complete.
        if let Some(task) = task.take() {
            task.abort();
        }
        self.interrupt_subscribers(|| {
            CoreError::Unavailable("the host connection was stopped".into())
        });
        self.reset_connection_facts();
        self.publish_end_state(ConnectionState::Disconnected);
        self.running.store(false, Ordering::SeqCst);
    }

    /// Callbacks acquire a strong reference only while delivering work.
    /// Serialize delivery with stop so a late event cannot undo disconnect.
    fn while_active<T>(owner: &Weak<Self>, f: impl FnOnce(&Self) -> T) -> Option<T> {
        let owner = owner.upgrade()?;
        let _task = owner.task.lock().expect("connection task");
        if owner.stop.load(Ordering::SeqCst) {
            return None;
        }
        Some(f(&owner))
    }

    async fn run(
        owner: Weak<Self>,
        input: ConnectionInput,
        publisher: Arc<PublisherSlot>,
        request_lane: Arc<RequestLaneSlot>,
        recycle_rx: watch::Receiver<Recycle>,
    ) {
        let mut client = DeviceWsClient::with_diagnostics(
            input.settings,
            &input.host_id,
            &input.device_id,
            input.token,
            input.diagnostics,
        );
        client = client
            .with_recycle(recycle_rx)
            .with_connectivity_wake(input.runtime.subscribe_connectivity(&input.host_id));
        if let Some(session) = input.cloud_session {
            client = client.with_cloud_session(session);
        }
        if let Some(refresh) = input.permit_refresh {
            client = client.with_permit_refresh(refresh);
        }
        if let Some(expires_at) = input.permit_expires_at {
            client = client.with_permit_expiry(expires_at);
        }
        let route_refresh = input.route_refresh;
        let hub_lost = input.hub_lost;
        let last_route_check_ms = Arc::new(AtomicU64::new(0));
        let owner_for_refresh = owner.clone();
        let owner_for_fault = owner.clone();
        let client = Arc::new(client);
        request_lane.set(RequestLaneClient::with_fault_reporter(
            client.clone(),
            Arc::new(move |generation, reason| {
                if let Some(owner) = owner_for_fault.upgrade() {
                    owner.recycle_for(generation, reason);
                }
            }),
        ));
        let result = client
            .run(
                || {
                    input.runtime.is_revoked()
                        || owner
                            .upgrade()
                            .is_none_or(|owner| owner.stop.load(Ordering::SeqCst))
                },
                |envelope| {
                    Self::while_active(&owner, |owner| {
                        owner.fan_out(DeliveryClass::Control, envelope);
                    })
                    .is_some()
                },
                |envelope| {
                    Self::while_active(&owner, |owner| {
                        owner.fan_out(DeliveryClass::Live, envelope);
                    })
                    .is_some()
                },
                |notice| {
                    Self::while_active(&owner, |owner| owner.notices.dispatch(notice)).is_some()
                },
                |reply| {
                    Self::while_active(&owner, |owner| owner.dispatch_reply(reply)).unwrap_or(false)
                },
                |event| {
                    Self::while_active(&owner, |owner| match event {
                        // A host connection is ready once its channels are
                        // subscribed. Fail waiters from earlier generations.
                        WsConnectionEvent::Connected { generation } => {
                            let _gate = owner.recycle_gate.lock().expect("recycle gate");
                            // A new relay session invalidates every direct path
                            // bound to the previous channel/session key. The
                            // path must never survive the anchor it belongs to.
                            owner.detach_direct_path("anchor_reconnect");
                            owner.generation.store(generation, Ordering::SeqCst);
                            owner.queries.fail_before(generation);
                        }
                        WsConnectionEvent::Subscribed { .. } => {
                            owner.notices.reconnected();
                            owner.relay_ready.store(true, Ordering::SeqCst);
                            owner.project_connection_state();
                        }
                        WsConnectionEvent::HostPresence { online } => {
                            let was_connected =
                                owner.snapshot().state == ConnectionState::Connected;
                            owner.note_hub_presence(online);
                            // A presence frame never overrides a requested
                            // reconnect, an explicit stop or a revocation; only
                            // a relay-ready projection moves Connected/Offline.
                            if matches!(
                                owner.snapshot().state,
                                ConnectionState::Connected | ConnectionState::Offline
                            ) {
                                owner.project_connection_state();
                            }
                            // Interrupt active conversation/live subscribers
                            // immediately when the Hub goes offline so an open
                            // conversation does not stay stuck in `live` until
                            // a watch timeout, and clear the cached Noise
                            // channel generation so a restarted Hub gets a
                            // fresh handshake on the first try when presence
                            // recovers. The relay socket itself stays open.
                            if !online {
                                owner.detach_direct_path("hub_offline");
                                // The Hub dropped its channel registry, so the
                                // end-to-end channel and staged authority must
                                // not survive this presence transition.
                                owner.runtime.clear_channel(&owner.host_id);
                                if let Some(hub_lost) = hub_lost.as_ref() {
                                    hub_lost();
                                }
                                if was_connected {
                                    owner.interrupt_subscribers(|| CoreError::HostOffline);
                                }
                            }
                        }
                        WsConnectionEvent::Disconnected => {
                            owner.detach_direct_path("anchor_disconnected");
                            owner.publisher.clear();
                            owner.interrupt_subscribers(|| {
                                CoreError::Unavailable("device connection was interrupted".into())
                            });
                            owner.reset_connection_facts();
                            owner.set_state(ConnectionState::Reconnecting);
                            if let Some(refresh) = route_refresh.as_ref() {
                                const DEBOUNCE_MS: u64 = 10_000;
                                let now = crate::util::now_unix_ms() as u64;
                                let prev = last_route_check_ms.load(Ordering::Acquire);
                                if now.saturating_sub(prev) >= DEBOUNCE_MS
                                    && last_route_check_ms
                                        .compare_exchange(
                                            prev,
                                            now,
                                            Ordering::AcqRel,
                                            Ordering::Acquire,
                                        )
                                        .is_ok()
                                {
                                    let refresh = Arc::clone(refresh);
                                    let owner_weak = owner_for_refresh.clone();
                                    tokio::spawn(async move {
                                        if refresh().await {
                                            if let Some(conn) = owner_weak.upgrade() {
                                                conn.stop.store(true, Ordering::SeqCst);
                                            }
                                        }
                                    });
                                }
                            }
                        }
                    });
                },
                Some(&publisher),
            )
            .await;
        request_lane.clear();
        // This epilogue must always run. A route hook can set `stop` while the
        // transport is unwinding; clearing `running` must not be skipped or the
        // registry keeps handing out a dead handle forever.
        if let Some(owner) = owner.upgrade() {
            let _task = owner.task.lock().expect("connection task");
            // The transport loop ended: no relay session can back a direct path
            // any more, whether the ending is graceful or terminal.
            owner.detach_direct_path("anchor_terminal");
            if !owner.stop.load(Ordering::SeqCst) {
                match result {
                    Ok(()) => {
                        owner.interrupt_subscribers(|| {
                            CoreError::Unavailable("the host connection closed".into())
                        });
                        owner.reset_connection_facts();
                        owner.publish_end_state(ConnectionState::Offline);
                    }
                    Err(error) => {
                        let error = CoreError::from(error);
                        let code = error.code();
                        owner.interrupt_subscribers(|| terminal_error(Some(code)));
                        owner.reset_connection_facts();
                        let _ = owner
                            .runtime
                            .set_state(&owner.host_id, ConnectionState::Offline);
                        owner.update(ConnectionSnapshot::terminal(&owner.host_id, code));
                    }
                }
            }
            // Even when an explicit stop already published Disconnected, this
            // unconditional clear is what makes the handle non-running.
            owner.running.store(false, Ordering::SeqCst);
        }
    }
}

impl Drop for HostConnection {
    fn drop(&mut self) {
        if let Some(task) = self
            .task
            .get_mut()
            .unwrap_or_else(|error| error.into_inner())
            .take()
        {
            task.abort();
        }
        let direct = self
            .direct
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        if let Some(slot) = direct.slot.take() {
            slot.path.close();
        }
        if let Some(task) = direct.forwarder.take() {
            task.abort();
        }
    }
}

fn terminal_error(code: Option<&str>) -> CoreError {
    match code {
        Some("unauthorized" | "forbidden") => CoreError::Unauthorized,
        Some("revoked") => CoreError::Revoked,
        Some("not_paired") => CoreError::NotPaired,
        // Access closes a revoked session/device with 4403, which Core
        // classifies as `AuthorityClosed`; only its stable code string travels
        // in the snapshot. Reconstruct a terminal authority closure instead of
        // degrading it to a retryable `Unavailable`.
        Some("authority_closed") => CoreError::AuthorityClosed("authority_closed".into()),
        Some("protocol_version_incompatible") => CoreError::ProtocolIncompatible,
        Some(code) => CoreError::Unavailable(code.to_owned()),
        None => CoreError::Unavailable("host connection is not running".into()),
    }
}

/// Preserve an authoritative terminal connection reason on the request-lane
/// path. `wait_ready` already reports these through `CoreError`; commands must
/// not flatten them into a retryable "lane not ready" transport error, which
/// would retry a rejected credential and report a generic outage.
fn terminal_lane_error(code: Option<&str>) -> AccessError {
    use whalerein_proto::ErrorCode;
    let (status, wire, message) = match code {
        Some("unauthorized") => (401, ErrorCode::Unauthorized, "host connection unauthorized"),
        Some("forbidden") => (403, ErrorCode::Forbidden, "host connection forbidden"),
        Some("revoked") => (403, ErrorCode::Forbidden, "host connection revoked"),
        Some("not_paired") => (403, ErrorCode::Forbidden, "host connection is not paired"),
        Some("authority_closed") => (
            403,
            ErrorCode::Forbidden,
            "host connection authority closed",
        ),
        Some("protocol_version_incompatible") => (
            400,
            ErrorCode::ProtocolVersionIncompatible,
            "host connection protocol version is incompatible",
        ),
        Some(other) => (503, ErrorCode::Unavailable, other),
        None => return AccessError::transport("the host request lane is not ready"),
    };
    AccessError {
        kind: AccessErrorKind::Http,
        status: Some(status),
        code: Some(wire),
        message: message.to_owned(),
        reason: String::new(),
        meter: None,
        reset_at: None,
        retry_after_ms: None,
    }
}

/// Start one connection against an in-process test WebSocket server. The caller owns
/// the returned handle; dropping it stops the transport.
#[cfg(test)]
pub(crate) fn test_connection(
    settings: WsSettings,
    host_id: &str,
    device_id: &str,
    token: &str,
) -> Arc<HostConnection> {
    let (global, _) = broadcast::channel(8);
    HostConnection::start(
        ConnectionInput {
            host_id: host_id.to_owned(),
            device_id: device_id.to_owned(),
            settings,
            token: token.to_owned(),
            permit_refresh: None,
            permit_expires_at: None,
            route_refresh: None,
            hub_lost: None,
            cloud_session: None,
            runtime: Arc::new(Runtime::new()),
            diagnostics: Arc::new(Diagnostics::default()),
            queue_bytes: 64 * 1024,
        },
        global,
    )
}

/// The per-Core registry of host connections. A connection is created on first
/// demand and replaced once it has stopped.
pub(crate) struct HostConnections {
    entries: Mutex<HashMap<String, Arc<HostConnection>>>,
    changes: broadcast::Sender<ConnectionSnapshot>,
    catalog_changes: broadcast::Sender<(String, u64)>,
}

impl HostConnections {
    pub(crate) fn new() -> Self {
        let (changes, _) = broadcast::channel(64);
        let (catalog_changes, _) = broadcast::channel(64);
        Self {
            entries: Mutex::new(HashMap::new()),
            changes,
            catalog_changes,
        }
    }

    /// Current snapshot, including a connection that has stopped.
    pub(crate) fn snapshot(&self, host_id: &str) -> Option<ConnectionSnapshot> {
        self.entries
            .lock()
            .expect("connection registry")
            .get(host_id)
            .map(|entry| entry.snapshot())
    }

    pub(crate) fn subscribe(&self) -> broadcast::Receiver<ConnectionSnapshot> {
        self.changes.subscribe()
    }

    pub(crate) fn subscribe_catalog_changes(&self) -> broadcast::Receiver<(String, u64)> {
        self.catalog_changes.subscribe()
    }

    /// A running connection, if one exists.
    pub(crate) fn running(&self, host_id: &str) -> Option<Arc<HostConnection>> {
        let entries = self.entries.lock().expect("connection registry");
        entries
            .get(host_id)
            .filter(|entry| entry.is_running())
            .cloned()
    }

    /// Return a running connection, creating it when absent or stopped.
    pub(crate) fn connect(&self, input: ConnectionInput) -> Arc<HostConnection> {
        let mut entries = self.entries.lock().expect("connection registry");
        if let Some(existing) = entries.get(&input.host_id) {
            if existing.is_running() {
                return existing.clone();
            }
        }
        let host_id = input.host_id.clone();
        let connection = HostConnection::start_with_catalog(
            input,
            self.changes.clone(),
            self.catalog_changes.clone(),
        );
        entries.insert(host_id, connection.clone());
        connection
    }

    pub(crate) fn disconnect(&self, host_id: &str) {
        // Keep the entry: "stopped" and "never opened" are different facts, and
        // the app needs the first one to render a stable status after stopping.
        let entries = self.entries.lock().expect("connection registry");
        let Some(connection) = entries.get(host_id) else {
            return;
        };
        connection.stop();
    }
}

impl Drop for HostConnections {
    fn drop(&mut self) {
        let entries = self
            .entries
            .get_mut()
            .unwrap_or_else(|error| error.into_inner());
        for connection in entries.values() {
            connection.stop();
        }
    }
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod path_tests;
