//! Hub-side direct-path routing seam for the P2P-first transport.
//!
//! The Access WebSocket relay stays the mandatory anchor: it carries the whole
//! control plane (pairing, SIGMA-I handshakes, grant renewal, revocation,
//! presence) and remains the fallback data plane. [`DevicePathDispatcher`] is
//! the single seam that lets the Host prefer an optional, hot-pluggable direct
//! path for the two best-effort data classes (`event` and `live`) while every
//! failure falls back to the existing relay lanes without blocking the router.
//!
//! Phase 1 ships no direct transport: no production code registers a
//! [`DeviceDirectPath`], so every outbound frame takes the relay path exactly as
//! before and the eviction hooks below are no-ops.
//!
//! # Ownership
//!
//! [`DevicePathDispatcher`] is owned by [`HostRouter`] behind an `Arc`. The
//! `Outbox` only holds a `Weak` reference, so the dispatcher never owns the
//! router or the outbox and no reference cycle can keep a finished transport
//! alive.
//!
//! # Result representation (plan Step 1.4, Hub half)
//!
//! The Access relay keeps choosing inline versus referenced result bodies from
//! the existing `result_inline_limit()` exactly as before. A direct path
//! advertises its own limit through [`DeviceDirectPath::max_inline_bytes`] and
//! [`DevicePathDispatcher::max_inline_bytes_for`], which Phase 2 will consult
//! when it adds a real direct transport. Phase 1 deliberately does not thread a
//! per-path limit into [`HostRouter::handle`]: the direct inbound adapter must
//! reuse the exact relay dispatch (same SIGMA-I, permissions and routing), and a
//! referenced result body stays valid for a direct caller because Access serves
//! the object bytes. Threading a path limit through `handle` would change
//! externally visible wire behavior even when no direct path exists.

// Phase 1 compiles the complete seam but registers no direct transport yet, so
// the registration and trusted-inbound APIs are reachable from tests only until
// Phase 2 supplies a real direct transport. They stay compiled-in because they
// are the documented Phase 2 entry point, hence the scoped dead-code allowance
// instead of deleting them.
#![allow(dead_code)]

use std::collections::HashMap;
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard};

use whalerein_proto::{
    ErrorCode, EventEnvelope, HostRequest, HostResult, OnlineStatus, RequestKind,
};

use super::router::HostRouter;
use crate::DeviceId;

/// Rejection detail for a direct inbound request that is not a plain query.
const DIRECT_QUERY_ONLY: &str = "direct path accepts only query requests";
/// Rejection detail for a direct inbound request whose trusted grant generation
/// has been revoked.
const DIRECT_GRANT_REVOKED: &str = "direct path grant is revoked";
/// Rejection detail for a proof-bound direct binding that names no managed App
/// session, so the Host's authority gate cannot be satisfied. Mirrors the
/// Host proof gate's detail for an empty session id.
const DIRECT_SESSION_AUTHORITY_REQUIRED: &str = "session authority required";

/// Trusted identity and generation context for one Hub-side direct path.
///
/// The Hub derives every field from the already-authenticated Access anchor and
/// its grant/enrollment state, never from values reported by the direct peer.
/// The outbound dispatcher indexes paths by this binding, and the inbound
/// adapter overwrites the matching request fields from it before dispatch.
#[derive(Clone, Debug, PartialEq, Eq)]
pub(crate) struct DirectPeerBinding {
    /// Device the authenticated grant belongs to.
    pub(crate) device_id: String,
    /// SIGMA-I channel id installed on the Access anchor that this direct path
    /// is bound to. Used as the exact outbound routing key so concurrent
    /// connections of the same Device (direct or relay-only) never cross-talk.
    pub(crate) channel_id: String,
    /// Access connection instance (`<access-epoch>:<connection-instance>`) the
    /// direct path was upgraded from.
    pub(crate) connection_ref: String,
    /// Grant generation captured by Access at query admission.
    pub(crate) grant_generation: u64,
    /// Managed enrollment generation captured by Access at query admission.
    pub(crate) enrollment_generation: u64,
    /// Managed App session bound to this direct path by Access/Hub, or empty
    /// for standalone/unmanaged paths. Never taken from the direct peer.
    pub(crate) device_session_id: String,
    /// Whether the Hub must require an installed, exact-scope ScopedAuthority
    /// for `device_session_id` before dispatch. Hub-derived: standalone/unmanaged
    /// paths use `false`; proof-less legacy managed paths use `<session>`/`false`;
    /// proof-bound managed paths use `<session>`/`true`. Never taken from the
    /// direct peer.
    pub(crate) proof_expected: bool,
}

/// One optional direct transport bound to an authenticated Device connection.
///
/// Implementations are strictly non-blocking on the send paths: a full or
/// closed path returns `Err(())` immediately so the caller evicts it and falls
/// back to the Access relay. Control-plane traffic (`SessionAlert`, `HostReady`,
/// durable command results) never enters this trait.
pub(crate) trait DeviceDirectPath: Send + Sync {
    /// Trusted binding derived by the Hub from the Access anchor/grant state.
    fn binding(&self) -> &DirectPeerBinding;

    /// Whether the path can carry a frame right now. A closed path reports
    /// `false` immediately so the dispatcher drops it on the next lookup.
    fn is_usable(&self) -> bool;

    /// Inline body limit this path advertises (bytes). Phase 2 consults it when
    /// choosing between inline and referenced payloads.
    fn max_inline_bytes(&self) -> usize;

    /// Strictly non-blocking; `Err(())` when closed or full so the caller
    /// evicts and falls back to Access.
    fn try_send_event(&self, envelope: EventEnvelope) -> Result<(), ()>;

    /// Strictly non-blocking; `Err(())` falls back to the Access live lane.
    fn try_send_live(&self, envelope: EventEnvelope) -> Result<(), ()>;

    /// Close the path. Must not block and must be idempotent.
    fn close(&self);
}

/// Key of the direct-path table: one entry per `(device_id, channel_id)`,
/// matching the `channel_id` already carried on every [`EventEnvelope`].
/// Several clients of one Device (including a mix of direct and relay-only
/// connections) coexist without overwriting each other or cross-talking.
type DirectPathKey = (String, String);

/// Long-lived direct-path table owned by [`HostRouter`] and referenced weakly by
/// the `Outbox`.
///
/// # Relay-only fast path
///
/// `path_count` mirrors the table length so the production Phase 1 default
/// (no direct paths) pays one atomic load per outbound frame instead of a table
/// lock. The counter is only a hint: a stale zero costs at most one relay
/// fallback that would have gone direct anyway.
#[derive(Default)]
pub(crate) struct DevicePathDispatcher {
    paths: Mutex<HashMap<DirectPathKey, Arc<dyn DeviceDirectPath>>>,
    path_count: AtomicUsize,
}

impl DevicePathDispatcher {
    pub(crate) fn new() -> Self {
        Self::default()
    }

    /// Cheap lock-free probe for the outbox fast path. Production Phase 1
    /// registers no direct transport, so an outbound frame must not pay an
    /// owned-envelope clone just to discover the table is empty.
    pub(crate) fn has_registered_paths(&self) -> bool {
        self.path_count.load(Ordering::Relaxed) != 0
    }

    fn lock(&self) -> MutexGuard<'_, HashMap<DirectPathKey, Arc<dyn DeviceDirectPath>>> {
        self.paths
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    /// Register one path, keyed by `(device_id, channel_id)`.
    ///
    /// Registering the same key replaces the previous path and closes it. A
    /// different `channel_id` for the same Device is a distinct entry and both
    /// coexist, so two CLI processes cannot cross-talk. An empty `device_id`,
    /// `channel_id` or `connection_ref` cannot address a route and is rejected.
    /// A proof-bound binding that does not name its managed App session is also
    /// rejected: its proof policy can never be satisfied, so it must fail closed
    /// before any path becomes reachable.
    pub(crate) fn register(&self, path: Arc<dyn DeviceDirectPath>) -> Result<(), ()> {
        let binding = path.binding();
        if binding.device_id.is_empty()
            || binding.channel_id.is_empty()
            || binding.connection_ref.is_empty()
            || !binding_can_satisfy_proof_policy(binding)
        {
            return Err(());
        }
        let key = (binding.device_id.clone(), binding.channel_id.clone());
        let replaced = {
            let mut paths = self.lock();
            let replaced = paths.insert(key, path);
            self.path_count.store(paths.len(), Ordering::Relaxed);
            replaced
        };
        // Close outside the table lock: a path implementation may take its own
        // locks or drop channels while closing.
        if let Some(replaced) = replaced {
            replaced.close();
        }
        Ok(())
    }

    /// Close and remove every channel of one Device.
    pub(crate) fn evict_device(&self, device_id: &str) {
        let removed = {
            let mut paths = self.lock();
            let keys: Vec<DirectPathKey> = paths
                .keys()
                .filter(|key| key.0 == device_id)
                .cloned()
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(path) = paths.remove(&key) {
                    removed.push(path);
                }
            }
            self.path_count.store(paths.len(), Ordering::Relaxed);
            removed
        };
        for path in removed {
            path.close();
        }
    }

    /// Close and remove every direct path anchored on one Access connection
    /// instance of a Device, leaving sibling connections untouched.
    pub(crate) fn evict_connection(&self, device_id: &str, connection_ref: &str) {
        let removed = {
            let mut paths = self.lock();
            let keys: Vec<DirectPathKey> = paths
                .iter()
                .filter(|(key, path)| {
                    key.0 == device_id && path.binding().connection_ref == connection_ref
                })
                .map(|(key, _)| key.clone())
                .collect();
            let mut removed = Vec::with_capacity(keys.len());
            for key in keys {
                if let Some(path) = paths.remove(&key) {
                    removed.push(path);
                }
            }
            self.path_count.store(paths.len(), Ordering::Relaxed);
            removed
        };
        for path in removed {
            path.close();
        }
    }

    /// Close and remove every registered path. Used when the Access anchor that
    /// authenticated them is detached (reconnect or transport stop).
    pub(crate) fn evict_all(&self) {
        let removed: Vec<Arc<dyn DeviceDirectPath>> = {
            let mut paths = self.lock();
            let removed = paths.drain().map(|(_, path)| path).collect();
            self.path_count.store(0, Ordering::Relaxed);
            removed
        };
        for path in removed {
            path.close();
        }
    }

    /// Try to deliver one committed `event` frame on the exact
    /// `(device_id, envelope.channel_id)` direct path.
    ///
    /// Returns `true` only when that exact direct path accepted the frame.
    /// `false` means the caller must use the Access relay: no path is
    /// registered for that channel, the channel's path is unusable (evicted
    /// here), or the path returned `Err(())` (evicted here).
    pub(crate) fn try_send_event(&self, device_id: &str, envelope: EventEnvelope) -> bool {
        if self.path_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.try_send(device_id, envelope, false)
    }

    /// Try to deliver one best-effort `live` preview frame on the exact
    /// `(device_id, envelope.channel_id)` direct path.
    ///
    /// Semantics match [`Self::try_send_event`]; `false` falls back to the
    /// Access live lane.
    pub(crate) fn try_send_live(&self, device_id: &str, envelope: EventEnvelope) -> bool {
        if self.path_count.load(Ordering::Relaxed) == 0 {
            return false;
        }
        self.try_send(device_id, envelope, true)
    }

    fn try_send(&self, device_id: &str, envelope: EventEnvelope, live: bool) -> bool {
        if envelope.channel_id.is_empty() {
            return false;
        }
        let key = (device_id.to_owned(), envelope.channel_id.clone());
        let (candidate, evicted) = {
            let mut paths = self.lock();
            match paths.get(&key) {
                Some(path) if path.is_usable() => (Some(Arc::clone(path)), None),
                Some(_) => {
                    // A closed or broken path is dropped on first sight instead
                    // of being retried by every later frame.
                    let removed = paths.remove(&key);
                    self.path_count.store(paths.len(), Ordering::Relaxed);
                    (None, removed)
                }
                None => (None, None),
            }
        };
        if let Some(path) = evicted {
            path.close();
        }
        let Some(path) = candidate else {
            return false;
        };
        let delivered = if live {
            path.try_send_live(envelope)
        } else {
            path.try_send_event(envelope)
        };
        if delivered.is_ok() {
            return true;
        }
        self.evict_path(&key, &path);
        false
    }

    /// Evict one path only if the table still maps its key to that exact path,
    /// so a concurrently registered replacement is never closed by mistake.
    fn evict_path(&self, key: &DirectPathKey, expected: &Arc<dyn DeviceDirectPath>) {
        let removed = {
            let mut paths = self.lock();
            let same = paths
                .get(key)
                .is_some_and(|current| Arc::ptr_eq(current, expected));
            let removed = if same { paths.remove(key) } else { None };
            self.path_count.store(paths.len(), Ordering::Relaxed);
            removed
        };
        if let Some(path) = removed {
            path.close();
        }
    }

    /// Inline body limit advertised by the registered `(device_id,
    /// channel_id)` path, if any. Usability is the caller's concern; this is
    /// a capability lookup for Phase 2 payload selection and for wiring/tests.
    pub(crate) fn max_inline_bytes_for(&self, device_id: &str, channel_id: &str) -> Option<usize> {
        let paths = self.lock();
        paths
            .get(&(device_id.to_owned(), channel_id.to_owned()))
            .map(|path| path.max_inline_bytes())
    }

    /// Number of registered paths. Test-only seam for routing-table assertions.
    #[cfg(test)]
    pub(crate) fn path_count(&self) -> usize {
        self.path_count.load(Ordering::Relaxed)
    }
}

/// Whether the Hub-derived binding can name/clear the managed-session proof
/// policy it requires. Standalone (`""`/false) and legacy managed
/// (`<session>`/false) bindings are satisfiable without an authority; a
/// proof-bound binding must name a non-empty (trimmed) managed App session so
/// the Host authority gate can look up and exact-match its `ScopedAuthority`.
fn binding_can_satisfy_proof_policy(binding: &DirectPeerBinding) -> bool {
    !binding.proof_expected || !binding.device_session_id.trim().is_empty()
}

/// Overwrite every peer-reported routing identity *and* managed-session/proof
/// field with the Hub-derived binding. Called by
/// [`HostRouter::handle_direct_request`] before dispatch, so a compromised or
/// buggy direct peer cannot choose its own Device, connection affinity,
/// revocation generation, App session or proof policy. The peer can neither
/// downgrade `proof_expected` to skip the authority gate nor redirect
/// `device_session_id` to another session's staged authority.
fn apply_direct_binding(request: &mut HostRequest, binding: &DirectPeerBinding) {
    request.device_id.clone_from(&binding.device_id);
    request.channel_id.clone_from(&binding.channel_id);
    request.connection_ref.clone_from(&binding.connection_ref);
    request.grant_generation = binding.grant_generation;
    request.enrollment_generation = binding.enrollment_generation;
    request
        .device_session_id
        .clone_from(&binding.device_session_id);
    request.proof_expected = binding.proof_expected;
}

impl HostRouter {
    /// The dispatcher owned by this router, for wiring and tests.
    pub(crate) fn dispatcher(&self) -> Arc<DevicePathDispatcher> {
        Arc::clone(&self.dispatcher)
    }

    /// Register one trusted direct path for an already-authenticated Device.
    ///
    /// Registration is refused while the binding's grant generation is revoked,
    /// mirroring the WebSocket handshake fence, and when a proof-bound binding
    /// cannot name its managed App session (fail closed before direct inbound
    /// becomes reachable). The enrollment generation is carried for the direct
    /// inbound adapter (and Phase 2) but cannot be validated here: Access owns
    /// the managed enrollment revision.
    pub(crate) fn register_direct_path(&self, path: Arc<dyn DeviceDirectPath>) -> Result<(), ()> {
        let device = DeviceId::parse(path.binding().device_id.clone()).map_err(|_| ())?;
        if self.device_revoked(&device, path.binding().grant_generation) {
            return Err(());
        }
        self.dispatcher.register(path)
    }

    /// Dispatch one inbound request that arrived over a trusted direct path.
    ///
    /// Only plain queries are accepted: `Handshake`, `Command`, `SelfStatus`
    /// and every other kind are rejected before they can reach
    /// [`HostRouter::handle`], because the control plane and durable command
    /// queue stay pinned to the Access relay. A revoked or stale grant
    /// generation is rejected as well.
    ///
    /// Every routing identity field, `device_session_id` and `proof_expected`
    /// are then overwritten from the trusted `binding`, and the request reuses
    /// the exact relay dispatch (same SIGMA-I decryption, proof/authority gate,
    /// permission checks and routing). If the binding claims a proof-bound
    /// managed session without naming it, the request is rejected Unauthorized
    /// before dispatch. The returned [`HostResult`] belongs to
    /// the caller, which must write it back on the same direct path: it is never
    /// routed to the Access WebSocket result channel, whose in-memory waiter
    /// table has no entry for a direct request id.
    pub(crate) async fn handle_direct_request(
        &self,
        binding: &DirectPeerBinding,
        mut request: HostRequest,
    ) -> Option<HostResult> {
        if RequestKind::try_from(request.kind) != Ok(RequestKind::Query) {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                DIRECT_QUERY_ONLY,
            ));
        }
        let Ok(device) = DeviceId::parse(binding.device_id.clone()) else {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::InvalidArgument,
                "direct path binding device id is invalid",
            ));
        };
        if self.device_revoked(&device, binding.grant_generation) {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Forbidden,
                DIRECT_GRANT_REVOKED,
            ));
        }
        apply_direct_binding(&mut request, binding);
        if !binding_can_satisfy_proof_policy(binding) {
            return Some(self.reply(
                &request,
                OnlineStatus::Rejected,
                ErrorCode::Unauthorized,
                DIRECT_SESSION_AUTHORITY_REQUIRED,
            ));
        }
        self.handle(request).await
    }
}

/// Test-only in-memory [`DeviceDirectPath`] built from unbounded channels and
/// atomic flags, used to exercise direct/relay routing without a network.
#[cfg(test)]
pub(crate) mod test_support {
    use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
    use std::sync::Arc;

    use tokio::sync::mpsc;
    use whalerein_proto::EventEnvelope;

    use super::{DeviceDirectPath, DirectPeerBinding};

    /// One in-memory direct path plus the receivers a test drains.
    pub(crate) struct InMemoryDirectPath {
        pub(crate) path: Arc<InMemoryDeviceDirectPath>,
        pub(crate) events: mpsc::UnboundedReceiver<EventEnvelope>,
        pub(crate) live: mpsc::UnboundedReceiver<EventEnvelope>,
    }

    impl InMemoryDirectPath {
        pub(crate) fn new(
            device_id: &str,
            channel_id: &str,
            connection_ref: &str,
            max_inline_bytes: usize,
        ) -> Self {
            Self::with_binding(
                device_id,
                channel_id,
                connection_ref,
                0,
                0,
                "",
                false,
                max_inline_bytes,
            )
        }

        pub(crate) fn with_generations(
            device_id: &str,
            channel_id: &str,
            connection_ref: &str,
            grant_generation: u64,
            enrollment_generation: u64,
            max_inline_bytes: usize,
        ) -> Self {
            Self::with_binding(
                device_id,
                channel_id,
                connection_ref,
                grant_generation,
                enrollment_generation,
                "",
                false,
                max_inline_bytes,
            )
        }

        /// Build a path whose trusted Hub binding also carries the managed App
        /// session and proof policy (`device_session_id`, `proof_expected`).
        #[allow(clippy::too_many_arguments)]
        pub(crate) fn with_binding(
            device_id: &str,
            channel_id: &str,
            connection_ref: &str,
            grant_generation: u64,
            enrollment_generation: u64,
            device_session_id: &str,
            proof_expected: bool,
            max_inline_bytes: usize,
        ) -> Self {
            let (events, event_rx) = mpsc::unbounded_channel();
            let (live, live_rx) = mpsc::unbounded_channel();
            Self {
                path: Arc::new(InMemoryDeviceDirectPath {
                    binding: DirectPeerBinding {
                        device_id: device_id.to_owned(),
                        channel_id: channel_id.to_owned(),
                        connection_ref: connection_ref.to_owned(),
                        grant_generation,
                        enrollment_generation,
                        device_session_id: device_session_id.to_owned(),
                        proof_expected,
                    },
                    max_inline_bytes,
                    usable: AtomicBool::new(true),
                    closed: AtomicBool::new(false),
                    close_count: AtomicUsize::new(0),
                    fail_events: AtomicBool::new(false),
                    fail_live: AtomicBool::new(false),
                    events,
                    live,
                }),
                events: event_rx,
                live: live_rx,
            }
        }

        /// Convert the harness into the trait object a router registers.
        pub(crate) fn as_path(&self) -> Arc<dyn DeviceDirectPath> {
            Arc::clone(&self.path) as Arc<dyn DeviceDirectPath>
        }

        pub(crate) fn reject_events(&self) {
            self.path.fail_events.store(true, Ordering::SeqCst);
        }

        pub(crate) fn reject_live(&self) {
            self.path.fail_live.store(true, Ordering::SeqCst);
        }

        /// Make the path report `is_usable() == false`, as a closed socket would.
        pub(crate) fn become_unusable(&self) {
            self.path.usable.store(false, Ordering::SeqCst);
        }

        pub(crate) fn is_closed(&self) -> bool {
            self.path.is_closed()
        }

        pub(crate) fn close_count(&self) -> usize {
            self.path.close_count.load(Ordering::SeqCst)
        }
    }

    pub(crate) struct InMemoryDeviceDirectPath {
        binding: DirectPeerBinding,
        max_inline_bytes: usize,
        usable: AtomicBool,
        closed: AtomicBool,
        close_count: AtomicUsize,
        fail_events: AtomicBool,
        fail_live: AtomicBool,
        events: mpsc::UnboundedSender<EventEnvelope>,
        live: mpsc::UnboundedSender<EventEnvelope>,
    }

    impl InMemoryDeviceDirectPath {
        pub(crate) fn is_closed(&self) -> bool {
            self.closed.load(Ordering::SeqCst)
        }
    }

    impl DeviceDirectPath for InMemoryDeviceDirectPath {
        fn binding(&self) -> &DirectPeerBinding {
            &self.binding
        }

        fn is_usable(&self) -> bool {
            self.usable.load(Ordering::SeqCst) && !self.closed.load(Ordering::SeqCst)
        }

        fn max_inline_bytes(&self) -> usize {
            self.max_inline_bytes
        }

        fn try_send_event(&self, envelope: EventEnvelope) -> Result<(), ()> {
            if !self.is_usable() || self.fail_events.load(Ordering::SeqCst) {
                return Err(());
            }
            self.events.send(envelope).map_err(|_| ())
        }

        fn try_send_live(&self, envelope: EventEnvelope) -> Result<(), ()> {
            if !self.is_usable() || self.fail_live.load(Ordering::SeqCst) {
                return Err(());
            }
            self.live.send(envelope).map_err(|_| ())
        }

        fn close(&self) {
            self.closed.store(true, Ordering::SeqCst);
            self.close_count.fetch_add(1, Ordering::SeqCst);
        }
    }
}

#[cfg(test)]
mod tests {
    use super::test_support::InMemoryDirectPath;
    use super::*;

    fn register(dispatcher: &DevicePathDispatcher, path: &InMemoryDirectPath) {
        dispatcher.register(path.as_path()).expect("path registers");
    }

    fn envelope(device_id: &str, channel_id: &str) -> EventEnvelope {
        EventEnvelope {
            device_id: device_id.to_owned(),
            channel_id: channel_id.to_owned(),
            ..Default::default()
        }
    }

    #[test]
    fn registering_the_same_key_replaces_and_closes_the_older_path() {
        let dispatcher = DevicePathDispatcher::new();
        let first = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        let second = InMemoryDirectPath::new("phone", "chan-1", "conn-2", 2048);
        register(&dispatcher, &first);
        register(&dispatcher, &second);
        assert_eq!(dispatcher.path_count(), 1);
        assert!(first.is_closed(), "the replaced path is closed");
        assert_eq!(first.close_count(), 1);
        assert!(!second.is_closed());
        assert_eq!(
            dispatcher.max_inline_bytes_for("phone", "chan-1"),
            Some(2048),
            "the replacement owns the key"
        );
    }

    #[test]
    fn different_channels_for_one_device_coexist_and_route_independently() {
        let dispatcher = DevicePathDispatcher::new();
        let mut first = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        let mut second = InMemoryDirectPath::new("phone", "chan-2", "conn-2", 2048);
        register(&dispatcher, &first);
        register(&dispatcher, &second);
        assert_eq!(dispatcher.path_count(), 2);
        assert!(dispatcher.try_send_event("phone", envelope("phone", "chan-1")));
        assert!(dispatcher.try_send_live("phone", envelope("phone", "chan-2")));
        assert_eq!(
            first.events.try_recv().expect("chan-1 event").channel_id,
            "chan-1"
        );
        assert!(first.live.try_recv().is_err());
        assert_eq!(
            second.live.try_recv().expect("chan-2 live").channel_id,
            "chan-2"
        );
        assert!(second.events.try_recv().is_err());
        assert!(
            !dispatcher.try_send_event("phone", envelope("phone", "chan-relay-only")),
            "an unregistered channel of the same Device stays on the relay"
        );
        assert!(
            !dispatcher.try_send_event("phone", envelope("phone", "")),
            "an empty channel_id never guesses a direct path"
        );
        assert!(!first.is_closed());
        assert!(!second.is_closed());
        assert_eq!(
            dispatcher.max_inline_bytes_for("phone", "chan-1"),
            Some(1024)
        );
        assert_eq!(
            dispatcher.max_inline_bytes_for("phone", "chan-2"),
            Some(2048)
        );
    }

    #[test]
    fn evict_connection_only_removes_paths_bound_to_that_connection_ref() {
        let dispatcher = DevicePathDispatcher::new();
        let first = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        let second = InMemoryDirectPath::new("phone", "chan-2", "conn-2", 2048);
        register(&dispatcher, &first);
        register(&dispatcher, &second);
        dispatcher.evict_connection("phone", "conn-1");
        assert!(first.is_closed());
        assert!(!second.is_closed());
        assert_eq!(dispatcher.path_count(), 1);
    }

    #[test]
    fn a_failed_direct_send_evicts_the_path_and_falls_back() {
        let dispatcher = DevicePathDispatcher::new();
        let failed = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        failed.reject_events();
        register(&dispatcher, &failed);
        assert!(!dispatcher.try_send_event("phone", envelope("phone", "chan-1")));
        assert!(failed.is_closed(), "a full or broken path is evicted");
        assert_eq!(dispatcher.path_count(), 0);
        assert_eq!(dispatcher.max_inline_bytes_for("phone", "chan-1"), None);
    }

    #[test]
    fn a_failed_direct_live_send_evicts_the_path_and_falls_back() {
        let dispatcher = DevicePathDispatcher::new();
        let failed = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        failed.reject_live();
        register(&dispatcher, &failed);
        assert!(!dispatcher.try_send_live("phone", envelope("phone", "chan-1")));
        assert!(failed.is_closed());
        assert_eq!(dispatcher.path_count(), 0);
    }

    #[test]
    fn an_unusable_path_is_evicted_on_the_first_routed_frame() {
        let dispatcher = DevicePathDispatcher::new();
        let unusable = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        unusable.become_unusable();
        register(&dispatcher, &unusable);
        assert!(!dispatcher.try_send_event("phone", envelope("phone", "chan-1")));
        assert!(unusable.is_closed());
        assert_eq!(dispatcher.path_count(), 0);
    }

    #[test]
    fn a_usable_single_path_delivers_events_and_live_frames() {
        let dispatcher = DevicePathDispatcher::new();
        let mut path = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        register(&dispatcher, &path);
        assert!(dispatcher.try_send_event("phone", envelope("phone", "chan-1")));
        assert!(dispatcher.try_send_live("phone", envelope("phone", "chan-1")));
        assert_eq!(
            path.events.try_recv().expect("event delivered").device_id,
            "phone"
        );
        assert_eq!(
            path.live.try_recv().expect("live delivered").device_id,
            "phone"
        );
        assert!(!path.is_closed());
        assert!(
            !dispatcher.try_send_event("tablet", envelope("tablet", "chan-1")),
            "an unregistered Device stays on the relay"
        );
    }

    #[test]
    fn evict_device_only_removes_the_named_device() {
        let dispatcher = DevicePathDispatcher::new();
        let first = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        let second = InMemoryDirectPath::new("phone", "chan-2", "conn-2", 1024);
        let other = InMemoryDirectPath::new("tablet", "chan-3", "conn-3", 1024);
        register(&dispatcher, &first);
        register(&dispatcher, &second);
        register(&dispatcher, &other);
        dispatcher.evict_device("phone");
        assert!(first.is_closed());
        assert!(second.is_closed());
        assert!(!other.is_closed());
        assert_eq!(dispatcher.path_count(), 1);
        assert_eq!(
            dispatcher.max_inline_bytes_for("tablet", "chan-3"),
            Some(1024)
        );
    }

    #[test]
    fn evict_all_closes_every_registered_path() {
        let dispatcher = DevicePathDispatcher::new();
        let first = InMemoryDirectPath::new("phone", "chan-1", "conn-1", 1024);
        let second = InMemoryDirectPath::new("tablet", "chan-2", "conn-2", 1024);
        register(&dispatcher, &first);
        register(&dispatcher, &second);
        dispatcher.evict_all();
        assert!(first.is_closed());
        assert!(second.is_closed());
        assert_eq!(dispatcher.path_count(), 0);
        assert_eq!(first.close_count(), 1);
    }

    #[test]
    fn an_empty_binding_cannot_address_a_route() {
        let dispatcher = DevicePathDispatcher::new();
        let empty_device = InMemoryDirectPath::new("", "chan-1", "conn-1", 1024);
        assert!(dispatcher.register(empty_device.as_path()).is_err());
        let empty_channel = InMemoryDirectPath::new("phone", "", "conn-1", 1024);
        assert!(dispatcher.register(empty_channel.as_path()).is_err());
        let empty_connection = InMemoryDirectPath::new("phone", "chan-1", "", 1024);
        assert!(dispatcher.register(empty_connection.as_path()).is_err());
        // A proof-bound binding that cannot name its managed App session is
        // invalid: proof policy cannot be satisfied, so registration fails closed.
        let unnamed_proof_session =
            InMemoryDirectPath::with_binding("phone", "chan-1", "conn-1", 0, 0, "", true, 1024);
        assert!(
            dispatcher
                .register(unnamed_proof_session.as_path())
                .is_err(),
            "a proof-bound direct path must name its managed App session"
        );
        let whitespace_proof_session =
            InMemoryDirectPath::with_binding("phone", "chan-1", "conn-1", 0, 0, "   ", true, 1024);
        assert!(
            dispatcher
                .register(whitespace_proof_session.as_path())
                .is_err(),
            "a whitespace-only proof session cannot satisfy the authority gate"
        );
        assert_eq!(dispatcher.path_count(), 0);
    }

    #[test]
    fn direct_binding_overwrites_every_peer_reported_field() {
        let binding = DirectPeerBinding {
            device_id: "phone".into(),
            channel_id: "chan-trusted".into(),
            connection_ref: "anchor-conn".into(),
            grant_generation: 9,
            enrollment_generation: 4,
            device_session_id: "session-trusted".into(),
            proof_expected: true,
        };
        let mut request = HostRequest {
            device_id: "evil-device".into(),
            channel_id: "evil-chan".into(),
            connection_ref: "peer-conn".into(),
            grant_generation: 1,
            enrollment_generation: 2,
            device_session_id: "evil-session".into(),
            proof_expected: false,
            ..Default::default()
        };
        apply_direct_binding(&mut request, &binding);
        assert_eq!(request.device_id, "phone");
        assert_eq!(request.channel_id, "chan-trusted");
        assert_eq!(request.connection_ref, "anchor-conn");
        assert_eq!(request.grant_generation, 9);
        assert_eq!(request.enrollment_generation, 4);
        assert_eq!(
            request.device_session_id, "session-trusted",
            "the trusted App-session binding wins over a peer-supplied session id"
        );
        assert!(
            request.proof_expected,
            "the trusted proof policy wins over a peer trying to clear proof_expected"
        );
    }
}
