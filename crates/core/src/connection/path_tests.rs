//! In-memory dual-path state-machine tests for the relay anchor + direct data
//! path seam.
//!
//! The fake below is the Phase 1 stand-in for a real LAN QUIC path: it publishes
//! queries into a captured list and emits inbound items on the same channel the
//! production Phase 2 transport will use. No network, no external dependency.

use std::sync::atomic::{AtomicBool, AtomicUsize, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use whalerein_proto::{EventEnvelope, HostRequest, HostResult, OnlineStatus, RequestKind};

use super::*;
use crate::access::transport::RELAY_EPOCH_V6;
use crate::api::test_support::ScriptedWsServer;

/// The smallest honest direct path: records publications and lets the test
/// inject inbound items.
struct InMemoryDirectPath {
    publishes: Mutex<Vec<HostRequest>>,
    usable: AtomicBool,
    closed: AtomicBool,
    fail_publish: AtomicBool,
    inline: usize,
    close_count: AtomicUsize,
}

impl InMemoryDirectPath {
    fn new(_events: mpsc::Sender<DataPathEvent>, inline: usize) -> Arc<Self> {
        Arc::new(Self {
            publishes: Mutex::new(Vec::new()),
            usable: AtomicBool::new(true),
            closed: AtomicBool::new(false),
            fail_publish: AtomicBool::new(false),
            inline,
            close_count: AtomicUsize::new(0),
        })
    }

    fn fail_publish(&self) {
        self.fail_publish.store(true, Ordering::SeqCst);
    }

    fn is_closed(&self) -> bool {
        self.closed.load(Ordering::SeqCst)
    }

    fn published(&self) -> Vec<HostRequest> {
        self.publishes.lock().expect("direct publishes").clone()
    }
}

impl DataPath for InMemoryDirectPath {
    fn kind(&self) -> &'static str {
        "direct"
    }

    fn is_usable(&self) -> bool {
        self.usable.load(Ordering::SeqCst) && !self.closed.load(Ordering::SeqCst)
    }

    fn max_inline_bytes(&self) -> usize {
        self.inline
    }

    fn publish_query(
        &self,
        request: HostRequest,
        _deadline_unix_ms: u64,
    ) -> path::PublishQueryFuture<'_> {
        if self.fail_publish.load(Ordering::SeqCst) || self.closed.load(Ordering::SeqCst) {
            return Box::pin(async { Err(AccessError::transport("direct publish failed")) });
        }
        self.publishes
            .lock()
            .expect("direct publishes")
            .push(request);
        Box::pin(async { Ok(()) })
    }

    fn close(&self) {
        self.closed.store(true, Ordering::SeqCst);
        self.close_count.fetch_add(1, Ordering::SeqCst);
    }
}

fn query_request(id: &str, kind: RequestKind, ttl: Duration) -> HostRequest {
    HostRequest {
        request_id: id.into(),
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        channel_id: "chan-1".into(),
        expires_at_unix_ms: crate::util::now_unix_ms() + ttl.as_millis() as i64,
        relay_version: RELAY_EPOCH_V6,
        kind: kind as i32,
        ..Default::default()
    }
}

async fn ready_connection() -> (Arc<HostConnection>, ScriptedWsServer) {
    let server = ScriptedWsServer::start().await;
    let settings = WsSettings::parse(&server.url()).expect("settings");
    let connection = test_connection(settings, "host-1", "device-1", "token");
    tokio::time::timeout(
        Duration::from_secs(5),
        connection.wait_ready(&Cancellation::new()),
    )
    .await
    .expect("connection became ready")
    .expect("ready");
    (connection, server)
}

struct DirectHarness {
    connection: Arc<HostConnection>,
    server: ScriptedWsServer,
    path: Arc<InMemoryDirectPath>,
    events: mpsc::Sender<DataPathEvent>,
}

impl DirectHarness {
    async fn start() -> Self {
        Self::start_with_inline(4096).await
    }

    async fn start_with_inline(inline: usize) -> Self {
        let (connection, server) = ready_connection().await;
        let (events, events_rx) = mpsc::channel(16);
        let path = InMemoryDirectPath::new(events.clone(), inline);
        connection
            .attach_direct_path(path.clone(), events_rx)
            .expect("direct path attaches to a connected anchor");
        Self {
            connection,
            server,
            path,
            events,
        }
    }

    async fn wait_published(&self) -> HostRequest {
        let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
        loop {
            if let Some(request) = self.path.published().first() {
                return request.clone();
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the direct path never received the query"
            );
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    }

    fn reply_for(request: &HostRequest) -> DataPathEvent {
        DataPathEvent::QueryReply(QueryReply {
            result: HostResult {
                request_id: request.request_id.clone(),
                host_id: request.host_id.clone(),
                device_id: request.device_id.clone(),
                channel_id: request.channel_id.clone(),
                status: OnlineStatus::Succeeded as i32,
                command_id: request.command_id.clone(),
                relay_version: RELAY_EPOCH_V6,
                ..Default::default()
            },
            connection_generation: 0,
        })
    }
}

fn spawn_query(
    connection: &Arc<HostConnection>,
    request: HostRequest,
    policy: QueryPolicy,
) -> tokio::task::JoinHandle<CoreResult<HostResult>> {
    let connection = Arc::clone(connection);
    tokio::spawn(async move {
        connection
            .query(&request, &Cancellation::new(), policy)
            .await
    })
}

#[tokio::test]
async fn hot_upgrade_routes_ordinary_queries_over_the_direct_path() {
    // Start on the anchor alone: the relay serves the path before the upgrade.
    let (connection, server) = ready_connection().await;
    let relay = connection
        .query(
            &query_request("q-relay", RequestKind::Query, Duration::from_secs(2)),
            &Cancellation::new(),
            QueryPolicy::CallerDeadline,
        )
        .await
        .expect("relay query");
    assert_eq!(relay.request_id, "q-relay");
    assert_eq!(server.seen_queries(), 1);
    let (events, events_rx) = mpsc::channel(16);
    let path = InMemoryDirectPath::new(events.clone(), 4096);
    connection
        .attach_direct_path(path.clone(), events_rx)
        .expect("direct path attaches");
    let harness = DirectHarness {
        connection,
        server,
        path,
        events,
    };
    let (subscription, _detach) = harness.connection.subscribe();
    let request = query_request("q-direct", RequestKind::Query, Duration::from_secs(2));
    let handle = spawn_query(&harness.connection, request, QueryPolicy::CallerDeadline);
    let published = harness.wait_published().await;
    assert_eq!(published.request_id, "q-direct");
    harness
        .events
        .send(DirectHarness::reply_for(&published))
        .await
        .expect("inject direct reply");
    let reply = handle.await.expect("query task").expect("direct reply");
    assert_eq!(reply.request_id, "q-direct");
    // Same-path end to end: the relay never saw the direct query, and the
    // anchor state plus the attached subscription stayed intact.
    assert_eq!(harness.server.seen_queries(), 1);
    assert_eq!(
        harness.connection.snapshot().state,
        crate::runtime::ConnectionState::Connected
    );
    assert!(!subscription.interrupted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn handshake_always_stays_on_the_relay_anchor() {
    let harness = DirectHarness::start().await;
    let reply = harness
        .connection
        .query(
            &query_request(
                "q-handshake",
                RequestKind::Handshake,
                Duration::from_secs(2),
            ),
            &Cancellation::new(),
            QueryPolicy::CallerDeadline,
        )
        .await
        .expect("handshake reply");
    assert_eq!(reply.request_id, "q-handshake");
    assert_eq!(harness.server.seen_queries(), 1);
    assert!(
        harness.path.published().is_empty(),
        "HANDSHAKE must never leave the relay anchor"
    );
}

#[tokio::test]
async fn direct_publish_failure_falls_back_without_recycling_the_anchor() {
    let harness = DirectHarness::start().await;
    harness.path.fail_publish();
    let (subscription, _detach) = harness.connection.subscribe();
    let reply = harness
        .connection
        .query(
            &query_request("q-fallback", RequestKind::Query, Duration::from_secs(2)),
            &Cancellation::new(),
            QueryPolicy::CallerDeadline,
        )
        .await
        .expect("the relay carried the fallback");
    assert_eq!(reply.request_id, "q-fallback");
    assert_eq!(harness.server.seen_queries(), 1);
    assert_eq!(harness.server.connections(), 1, "the anchor never recycled");
    assert_eq!(
        harness.connection.snapshot().state,
        crate::runtime::ConnectionState::Connected
    );
    assert!(harness.path.is_closed(), "the failed path was detached");
    assert!(!harness.connection.direct_path_attached());
    assert!(!subscription.interrupted.load(Ordering::SeqCst));
    assert!(harness.connection.is_running());
}

#[tokio::test]
async fn a_missed_direct_reply_budget_falls_back_to_the_relay() {
    let harness = DirectHarness::start().await;
    let policy = QueryPolicy::Read {
        attempt_budget: Duration::from_millis(80),
    };
    // The direct path accepts the publication but never answers.
    let reply = harness
        .connection
        .query(
            &query_request("q-timeout", RequestKind::Query, Duration::from_secs(2)),
            &Cancellation::new(),
            policy,
        )
        .await
        .expect("the relay carried the fallback");
    assert_eq!(reply.request_id, "q-timeout");
    assert_eq!(harness.server.seen_queries(), 1);
    assert_eq!(harness.server.connections(), 1);
    assert!(harness.path.is_closed());
    assert_eq!(
        harness.connection.snapshot().state,
        crate::runtime::ConnectionState::Connected
    );
}

#[tokio::test]
async fn direct_reply_completes_only_direct_waiters() {
    let (connection, _server) = ready_connection().await;
    let request = query_request("q-waiter", RequestKind::Query, Duration::from_secs(2));
    let (_direct_registration, mut direct) =
        connection
            .queries
            .register("host-1", "device-1", 1, &request, PathTag::Direct);
    let (_relay_registration, mut relay) =
        connection
            .queries
            .register("host-1", "device-1", 1, &request, PathTag::Relay);

    let reply = QueryReply {
        result: HostResult {
            request_id: request.request_id.clone(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            channel_id: "chan-1".into(),
            relay_version: RELAY_EPOCH_V6,
            ..Default::default()
        },
        connection_generation: 1,
    };
    assert!(connection.dispatch_reply(reply.clone()));
    assert_eq!(
        relay
            .try_recv()
            .expect("relay waiter")
            .expect("reply")
            .request_id,
        "q-waiter"
    );
    assert!(matches!(
        direct.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));

    let (_direct_registration, mut direct) =
        connection
            .queries
            .register("host-1", "device-1", 1, &request, PathTag::Direct);
    let (_relay_registration, mut relay) =
        connection
            .queries
            .register("host-1", "device-1", 1, &request, PathTag::Relay);
    connection.queries.drop_tagged(PathTag::Direct);
    assert!(matches!(
        direct.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Closed)
    ));
    assert!(matches!(
        relay.try_recv(),
        Err(tokio::sync::oneshot::error::TryRecvError::Empty)
    ));
}

#[tokio::test]
async fn direct_path_closed_in_flight_falls_back_to_the_relay_without_recycling_anchor() {
    let harness = DirectHarness::start().await;
    let (subscription, _detach) = harness.connection.subscribe();
    let request = query_request(
        "q-closed-midflight",
        RequestKind::Query,
        Duration::from_secs(2),
    );
    let handle = spawn_query(&harness.connection, request, QueryPolicy::CallerDeadline);
    let published = harness.wait_published().await;
    assert_eq!(published.request_id, "q-closed-midflight");
    assert_eq!(harness.server.seen_queries(), 0);

    // Direct path closes while the query is awaiting a reply: the in-flight
    // direct waiter must be woken for relay fallback rather than failing the
    // caller with Unavailable.
    harness
        .events
        .send(DataPathEvent::Closed)
        .await
        .expect("inject closed");

    let reply = handle
        .await
        .expect("query task")
        .expect("relay carried the fallback after direct close");
    assert_eq!(reply.request_id, "q-closed-midflight");
    assert_eq!(harness.server.seen_queries(), 1);
    assert_eq!(harness.server.connections(), 1, "the anchor never recycled");
    assert!(harness.path.is_closed());
    assert!(!harness.connection.direct_path_attached());
    assert_eq!(
        harness.connection.snapshot().state,
        crate::runtime::ConnectionState::Connected
    );
    assert!(!subscription.interrupted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn anchor_reconnect_detaches_and_closes_the_direct_path() {
    let harness = DirectHarness::start().await;
    let generation = harness.connection.generation();
    harness
        .connection
        .recycle_for(generation, "direct_path_test");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !harness.path.is_closed() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the anchor reconnect did not detach the direct path"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!harness.connection.direct_path_attached());
    // The replacement generation serves the anchor again without reviving the
    // old direct path.
    while harness.connection.snapshot().state != crate::runtime::ConnectionState::Connected {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the anchor did not reconnect"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!harness.connection.direct_path_attached());
    assert!(harness.path.is_closed());
    assert_eq!(harness.server.connections(), 2);
}

#[tokio::test]
async fn terminal_stop_closes_the_direct_path() {
    let harness = DirectHarness::start().await;
    harness.connection.stop();
    assert!(harness.path.is_closed());
    assert!(!harness.connection.direct_path_attached());
    assert_eq!(
        harness.connection.snapshot().state,
        crate::runtime::ConnectionState::Disconnected
    );
}

#[tokio::test]
async fn attaching_a_new_direct_path_closes_the_replaced_one() {
    let harness = DirectHarness::start().await;
    let (events, events_rx) = mpsc::channel(8);
    let replacement = InMemoryDirectPath::new(events.clone(), 2048);
    harness
        .connection
        .attach_direct_path(replacement.clone(), events_rx)
        .expect("replacement attaches");
    assert!(harness.path.is_closed());
    assert!(!replacement.is_closed());
    assert_eq!(harness.connection.max_inline_bytes(), 2048);
    let request = query_request("q-replaced", RequestKind::Query, Duration::from_secs(2));
    let handle = spawn_query(&harness.connection, request, QueryPolicy::CallerDeadline);
    let published = loop {
        if let Some(request) = replacement.published().first() {
            break request.clone();
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    };
    events
        .send(DirectHarness::reply_for(&published))
        .await
        .expect("inject direct reply");
    assert_eq!(
        handle
            .await
            .expect("query task")
            .expect("direct reply")
            .request_id,
        "q-replaced"
    );
}

#[tokio::test]
async fn max_inline_bytes_tracks_the_selected_path_and_requests_too_large_fall_back() {
    let harness = DirectHarness::start_with_inline(1).await;
    assert_eq!(harness.connection.max_inline_bytes(), 1);
    // A request cannot fit a one-byte inline path, so the relay carries it
    // unchanged (Phase 1 has no reference representation on direct paths).
    let reply = harness
        .connection
        .query(
            &query_request("q-large", RequestKind::Query, Duration::from_secs(2)),
            &Cancellation::new(),
            QueryPolicy::CallerDeadline,
        )
        .await
        .expect("relay fallback");
    assert_eq!(reply.request_id, "q-large");
    assert_eq!(harness.server.seen_queries(), 1);
    assert!(harness.path.published().is_empty());

    harness.connection.detach_direct_path("test");
    let relay_limit = WsSettings::parse(&harness.server.url())
        .expect("settings")
        .budget
        .inline_request_bytes() as usize;
    assert_eq!(harness.connection.max_inline_bytes(), relay_limit);
}

#[tokio::test]
async fn direct_path_requires_a_subscribed_anchor() {
    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(
        ConnectionInput {
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            settings: WsSettings::parse("ws://127.0.0.1:1").expect("settings"),
            token: "token".into(),
            permit_refresh: None,
            permit_expires_at: None,
            route_refresh: None,
            hub_lost: None,
            cloud_session: None,
            runtime: Arc::new(crate::runtime::Runtime::new()),
            diagnostics: Arc::new(crate::diagnostics::journal::Diagnostics::default()),
            queue_bytes: 64 * 1024,
        },
        global,
    );
    let (events, events_rx) = mpsc::channel(8);
    let path = InMemoryDirectPath::new(events, 4096);
    assert!(connection
        .attach_direct_path(path.clone(), events_rx)
        .is_err());
    assert!(path.is_closed());
}

#[test]
fn dual_path_duplicates_are_deduped_by_the_replay_window_and_reordering_is_tolerated() {
    use crate::security::channel::ChannelKeys;
    use crate::security::{EventAad, SecureChannel};
    use crate::sync::{open_event, OpenedEvent};

    let channel = SecureChannel::from_keys(
        ChannelKeys::from_split(([7u8; 32], [9u8; 32])),
        "chan-1",
        "host-1",
        "device-1",
    )
    .expect("channel");
    let payload = whalerein_proto::EventPayload {
        update: None,
        watch_closed: None,
        catalog_changed: Some(whalerein_proto::HostCatalogChanged { version: 1 }),
    };
    let seal = |created_at_unix_ms: i64| {
        let aad = EventAad {
            host_id: "host-1",
            device_id: "device-1",
            channel_id: "chan-1",
            created_at_unix_ms,
        };
        let frame = channel
            .seal_event(&aad, &payload.encode_to_vec())
            .expect("seal");
        EventEnvelope {
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            channel_id: "chan-1".into(),
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            created_at_unix_ms,
            relay_version: RELAY_EPOCH_V6,
            ..Default::default()
        }
    };
    let first = seal(1_000);
    let second = seal(2_000);

    // A direct-path delivery and a relay fan-out carry the same frame.
    assert!(matches!(
        open_event(&channel, &first),
        Ok(OpenedEvent::CatalogChanged(_))
    ));
    assert!(matches!(
        open_event(&channel, &first),
        Ok(OpenedEvent::Duplicate)
    ));
    // Mild reordering across the switch is tolerated by the sliding replay
    // window in both directions; neither frame fails or mis-decodes.
    assert!(matches!(
        open_event(&channel, &second),
        Ok(OpenedEvent::CatalogChanged(_))
    ));
    assert!(matches!(
        open_event(&channel, &first),
        Ok(OpenedEvent::Duplicate)
    ));
}

#[tokio::test]
async fn direct_inbound_events_merge_into_the_single_fan_out() {
    use crate::security::channel::ChannelKeys;
    use crate::security::{EventAad, SecureChannel};

    let harness = DirectHarness::start().await;
    let (subscription, _detach) = harness.connection.subscribe();
    let channel = SecureChannel::from_keys(
        ChannelKeys::from_split(([3u8; 32], [5u8; 32])),
        "chan-1",
        "host-1",
        "device-1",
    )
    .expect("channel");
    let payload = whalerein_proto::EventPayload {
        update: None,
        watch_closed: None,
        catalog_changed: None,
    };
    let aad = EventAad {
        host_id: "host-1",
        device_id: "device-1",
        channel_id: "chan-1",
        created_at_unix_ms: 3_000,
    };
    let frame = channel
        .seal_event(&aad, &payload.encode_to_vec())
        .expect("seal");
    let control = EventEnvelope {
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        channel_id: "chan-1".into(),
        nonce: frame.nonce.clone(),
        ciphertext: frame.ciphertext.clone(),
        created_at_unix_ms: 3_000,
        relay_version: RELAY_EPOCH_V6,
        ..Default::default()
    };
    let live = EventEnvelope {
        created_at_unix_ms: 3_001,
        ..control.clone()
    };
    harness
        .events
        .send(DataPathEvent::Event(control.clone()))
        .await
        .expect("direct control event");
    harness
        .events
        .send(DataPathEvent::Live(live.clone()))
        .await
        .expect("direct live event");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    let mut control_rx = subscription.control;
    let mut live_rx = subscription.live;
    let delivered = tokio::select! {
        event = control_rx.recv() => event,
        _ = tokio::time::sleep_until(deadline) => None,
    }
    .expect("control event reached the single fan-out");
    assert_eq!(delivered.envelope, control);
    let delivered = tokio::time::timeout(Duration::from_secs(5), live_rx.recv())
        .await
        .expect("live event timeout")
        .expect("live event");
    assert_eq!(delivered.envelope, live);
    assert!(!subscription.interrupted.load(Ordering::SeqCst));
}

#[tokio::test]
async fn relay_anchor_path_publishes_queries_and_survives_it_own_close() {
    let (connection, server) = ready_connection().await;
    assert_eq!(connection.relay_anchor.kind(), "relay");
    assert!(connection.relay_anchor.is_usable());
    let request = query_request("q-relay-anchor", RequestKind::Query, Duration::from_secs(2));
    let deadline = u64::try_from(request.expires_at_unix_ms).unwrap_or(0);
    connection
        .relay_anchor
        .publish_query(request, deadline)
        .await
        .expect("relay anchor publishes on the ready lane");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.seen_queries() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the relay anchor never wrote the query"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    // A data-path close never tears down the anchor socket, and the relay
    // capability stays available for later fallbacks.
    connection.relay_anchor.close();
    assert!(connection.relay_anchor.is_usable());
    assert_eq!(
        connection.snapshot().state,
        crate::runtime::ConnectionState::Connected
    );
}

#[test]
fn path_tags_have_stable_diagnostic_kinds() {
    assert_eq!(PathTag::Relay.kind(), "relay");
    assert_eq!(PathTag::Direct.kind(), "direct");
}

#[tokio::test]
async fn hub_offline_presence_detaches_and_closes_the_direct_path() {
    let (connection, relay) = super::tests::presence_connection().await;
    let (events, events_rx) = mpsc::channel(8);
    let path = InMemoryDirectPath::new(events, 4096);
    connection
        .attach_direct_path(path.clone(), events_rx)
        .expect("direct path attaches");
    assert!(connection.direct_path_attached());

    relay.publish_presence("host-1", false, true);
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !path.is_closed() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "Hub offline presence did not detach the direct path"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(!connection.direct_path_attached());
    assert_eq!(
        connection.snapshot().state,
        crate::runtime::ConnectionState::Offline
    );
    assert!(connection.snapshot().code.is_none());
}
