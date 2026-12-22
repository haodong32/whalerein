use super::*;

fn input(runtime: Arc<Runtime>) -> ConnectionInput {
    ConnectionInput {
        host_id: "host".into(),
        device_id: "device".into(),
        settings: WsSettings::parse("ws://127.0.0.1:8443").unwrap(),
        token: "test".into(),
        permit_refresh: None,
        permit_expires_at: None,
        route_refresh: None,
        cloud_session: None,
        runtime,
        diagnostics: Arc::new(Diagnostics::default()),
        queue_bytes: 64 * 1024,
    }
}

#[tokio::test]
async fn connection_task_does_not_own_the_connection() {
    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(input(Arc::new(Runtime::new())), global);
    let weak = Arc::downgrade(&connection);
    drop(connection);
    assert!(weak.upgrade().is_none());
}

#[tokio::test]
async fn disconnect_updates_runtime_during_connect_and_reconnect() {
    let connections = HostConnections::new();
    let runtime = Arc::new(Runtime::new());
    let connection = connections.connect(input(runtime.clone()));
    assert_eq!(runtime.state("host"), ConnectionState::Connecting);

    connections.disconnect("host");

    assert!(!connection.is_running());
    assert_eq!(connection.snapshot().state, ConnectionState::Disconnected);
    assert_eq!(runtime.state("host"), ConnectionState::Disconnected);

    let connection = connections.connect(input(runtime.clone()));
    connection.set_state(ConnectionState::Connected);
    connection.set_state(ConnectionState::Reconnecting);

    drop(connections);

    assert!(!connection.is_running());
    assert_eq!(connection.snapshot().state, ConnectionState::Disconnected);
    assert_eq!(runtime.state("host"), ConnectionState::Disconnected);
}

#[tokio::test]
async fn terminal_interruption_preserves_the_reason_for_queries_and_observers() {
    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(input(Arc::new(Runtime::new())), global);
    let (subscription, _detach) = connection.subscribe();
    let request = HostRequest {
        request_id: "query-1".into(),
        ..Default::default()
    };
    let (_registration, pending) = connection.queries.register("host", "device", 1, &request);

    connection.interrupt_subscribers(|| terminal_error(Some("protocol_version_incompatible")));

    assert!(matches!(
        pending.await.unwrap(),
        Err(CoreError::ProtocolIncompatible)
    ));
    assert!(subscription.interrupted.load(Ordering::SeqCst));
    assert!(matches!(
        subscription.error.lock().unwrap().take(),
        Some(CoreError::ProtocolIncompatible)
    ));
}

#[tokio::test]
async fn terminal_lane_failures_keep_their_terminal_outcome() {
    // Every terminal connection code must stay an authorization/upgrade
    // outcome on the request lane instead of becoming a retryable "lane not
    // ready" transport error. The Access wire vocabulary folds revoked and
    // not_paired into forbidden, but the error message must keep which
    // terminal reason ended the connection.
    let mut failures = Vec::new();
    for (snapshot_code, expected_code, authorization_lost, message_fragment) in [
        ("unauthorized", "unauthorized", true, "unauthorized"),
        ("forbidden", "forbidden", true, "forbidden"),
        ("revoked", "forbidden", true, "revoked"),
        ("not_paired", "forbidden", true, "not paired"),
        ("authority_closed", "forbidden", true, "authority closed"),
        (
            "protocol_version_incompatible",
            "protocol_version_incompatible",
            false,
            "incompatible",
        ),
    ] {
        let (connection, _server) = scripted_connection().await;
        connection.update(ConnectionSnapshot::terminal("host-1", snapshot_code));

        let error = match connection
            .wait_request_lane(tokio::time::Instant::now() + Duration::from_secs(1))
            .await
        {
            Ok(_) => panic!("terminal lane {snapshot_code} must not yield a request lane"),
            Err(error) => error,
        };
        assert!(
            !error.is_retryable_transport(),
            "terminal lane {snapshot_code} must not be retried as transport"
        );
        let core = CoreError::from(error);
        let code = core.code();
        let lost = core.device_authorization_lost();
        let display = core.to_string();
        if code != expected_code
            || lost != authorization_lost
            || !display.contains(message_fragment)
        {
            failures.push(format!(
                "{snapshot_code}: got code={code} authorization_lost={lost} display={display:?}, want code={expected_code} authorization_lost={authorization_lost} message containing {message_fragment:?}"
            ));
        }
    }
    assert!(
        failures.is_empty(),
        "terminal lane mapping drifted: {failures:#?}"
    );
}

#[tokio::test]
async fn authority_closed_terminal_snapshot_is_terminal_authority_loss() {
    // Access closes a revoked session/device with 4403; the connection records
    // the resulting `CoreError::AuthorityClosed` code string. Waiters must get
    // a terminal authority outcome instead of a retryable "unavailable".
    let (connection, _server) = scripted_connection().await;
    connection.update(ConnectionSnapshot::terminal("host-1", "authority_closed"));

    let ready = connection
        .wait_ready(&Cancellation::new())
        .await
        .expect_err("a terminal authority closure must not become ready");
    assert!(
        matches!(ready, CoreError::AuthorityClosed(_)),
        "wait_ready must preserve AuthorityClosed, got {ready:?}"
    );
    assert_eq!(ready.code(), "authority_closed");

    let lane = match connection
        .wait_request_lane(tokio::time::Instant::now() + Duration::from_secs(1))
        .await
    {
        Ok(_) => panic!("a terminal authority closure must not yield a request lane"),
        Err(error) => error,
    };
    assert!(
        !lane.is_retryable_transport(),
        "terminal authority closure must not be retried as transport"
    );
    let core = CoreError::from(lane);
    assert_eq!(core.code(), "forbidden");
    assert!(core.device_authorization_lost());
    assert!(
        core.to_string().contains("authority closed"),
        "lane error must name the authority closure: {core:?}"
    );
}

#[tokio::test]
async fn query_replies_are_fenced_by_generation_identity_target_and_deadline() {
    use crate::access::transport::RELAY_EPOCH_V6;
    use tokio::sync::oneshot::error::TryRecvError;

    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(input(Arc::new(Runtime::new())), global);
    let mut request = HostRequest {
        request_id: "query-1".into(),
        channel_id: "channel-1".into(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        ..Default::default()
    };
    let (_old_registration, mut old) = connection.queries.register("host", "device", 1, &request);
    let (_current_registration, mut current) =
        connection.queries.register("host", "device", 2, &request);
    connection.queries.fail_before(2);
    assert!(matches!(
        old.try_recv().unwrap(),
        Err(CoreError::Unavailable(_))
    ));
    assert!(matches!(current.try_recv(), Err(TryRecvError::Empty)));

    let reply = QueryReply {
        result: HostResult {
            host_id: "host".into(),
            device_id: "device".into(),
            request_id: request.request_id.clone(),
            channel_id: request.channel_id.clone(),
            relay_version: RELAY_EPOCH_V6,
            ..Default::default()
        },
        connection_generation: 2,
    };
    for change in [
        (|reply: &mut QueryReply| reply.connection_generation = 1) as fn(&mut QueryReply),
        |reply| reply.result.host_id = "wrong-host".into(),
        |reply| reply.result.device_id = "wrong-device".into(),
        |reply| reply.result.channel_id = "wrong-channel".into(),
        |reply| reply.result.relay_version = RELAY_EPOCH_V6 - 1,
    ] {
        let mut wrong = reply.clone();
        change(&mut wrong);
        assert!(connection.dispatch_reply(wrong));
        assert!(matches!(current.try_recv(), Err(TryRecvError::Empty)));
    }
    assert!(connection.dispatch_reply(reply.clone()));
    assert_eq!(current.try_recv().unwrap().unwrap().request_id, "query-1");

    request.expires_at_unix_ms = crate::util::now_unix_ms() - 1;
    let (_expired_registration, mut expired) =
        connection.queries.register("host", "device", 2, &request);
    assert!(matches!(expired.try_recv(), Err(TryRecvError::Empty)));
    assert!(connection.dispatch_reply(reply));
    assert!(matches!(
        expired.try_recv().unwrap(),
        Err(CoreError::Timeout)
    ));
}

#[test]
fn command_notices_keep_their_scope_when_one_waiter_is_full() {
    use tokio::sync::mpsc::error::TryRecvError;

    let notices = Arc::new(NoticeWaiters::default());
    let (blocked, _blocked_guard) = notices.register("h", "d", "r", "c");
    let (mut current, current_guard) = notices.register("h", "d", "r", "c");
    let (mut other, _other_guard) = notices.register("h", "d", "r", "other");
    let mut notice = RequestStateNotice {
        host_id: "h".into(),
        device_id: "d".into(),
        request_id: "r".into(),
        command_id: "c".into(),
        ..Default::default()
    };
    for _ in 0..=blocked.max_capacity() {
        notices.dispatch(&notice);
        assert!(matches!(current.try_recv(), Ok(NoticeEvent::Notice(value)) if *value == notice));
        assert!(matches!(other.try_recv(), Err(TryRecvError::Empty)));
    }
    assert_eq!(blocked.len(), blocked.max_capacity());

    drop(current_guard);
    notices.dispatch(&notice);
    assert!(matches!(
        current.try_recv(),
        Err(TryRecvError::Disconnected)
    ));

    notice.command_id = "other".into();
    notices.dispatch(&notice);
    assert!(matches!(other.try_recv(), Ok(NoticeEvent::Notice(value)) if *value == notice));
    notices.reconnected();
    assert!(matches!(other.try_recv(), Ok(NoticeEvent::Reconnected)));
}

#[tokio::test]
async fn observation_queue_reports_pressure_without_blocking_the_live_lane() {
    use crate::diagnostics::journal::{DiagnosticContext, DiagnosticEvent, DiagnosticSink};
    use crate::observation::bench::{BenchMode, CapturingSink, ManualClock, Producer};

    struct IgnoreDiagnostics;
    impl DiagnosticSink for IgnoreDiagnostics {
        fn on_event(&self, _: &DiagnosticEvent) {}
    }

    let sink = Arc::new(CapturingSink::new());
    let bench = BenchContext::with_clock(
        "test-run",
        "test-lifetime",
        Producer::Core,
        BenchMode::Trace,
        b"fixture",
        sink.clone(),
        Arc::new(ManualClock::new(10)),
    );
    let mut connection_input = input(Arc::new(Runtime::new()));
    connection_input.diagnostics = DiagnosticContext::new(Arc::new(IgnoreDiagnostics))
        .with_bench(bench)
        .0;
    let (global, _) = broadcast::channel(8);
    let connection = HostConnection::start(connection_input, global);
    let (mut subscriber, _guard) = connection.subscribe();
    let frame = EventEnvelope {
        ciphertext: vec![1],
        ..Default::default()
    };

    let capacity = subscriber.control.max_capacity();
    for _ in 0..=capacity {
        connection.fan_out(DeliveryClass::Control, &frame);
    }
    assert!(subscriber.overflow.load(Ordering::SeqCst));
    assert_eq!(subscriber.depth.load(Ordering::SeqCst), capacity);
    assert_eq!(
        subscriber.queued.load(Ordering::SeqCst),
        capacity * frame.encoded_len()
    );

    let oversized = EventEnvelope {
        ciphertext: vec![1; connection.queue_bytes],
        ..Default::default()
    };
    connection.fan_out(DeliveryClass::Live, &oversized);
    assert!(subscriber.live_overflow.load(Ordering::SeqCst));
    assert!(subscriber.live.try_recv().is_err());
    connection.fan_out(DeliveryClass::Live, &frame);
    assert_eq!(subscriber.live.try_recv().unwrap().envelope, frame);
    assert_eq!(subscriber.control.try_recv().unwrap().envelope, frame);

    let records = sink.records();
    let rejections: Vec<_> = records
        .iter()
        .filter_map(|record| match &record.event {
            BenchEvent::CoreEnqueue {
                accepted: false,
                reason: Some(reason),
                ..
            } => Some(reason.as_str()),
            _ => None,
        })
        .collect();
    assert_eq!(rejections, ["queue_full", "byte_budget"]);
}

#[tokio::test]
async fn catalog_marker_routes_control_events_and_trace_id_is_diagnostic_only() {
    use crate::security::channel::ChannelKeys;
    use crate::security::{EventAad, SecureChannel};

    let runtime = Arc::new(Runtime::new());
    let channel = SecureChannel::from_keys(
        ChannelKeys::from_split(([7u8; 32], [9u8; 32])),
        "chan-1",
        "host",
        "device",
    )
    .expect("channel");
    runtime.set_channel("host", channel.clone());
    let (global, _) = broadcast::channel(8);
    let (catalog_tx, mut catalog_rx) = broadcast::channel(8);
    let connection =
        HostConnection::start_with_catalog(input(Arc::clone(&runtime)), global, catalog_tx);
    let (mut subscriber, _guard) = connection.subscribe();
    let sealed = |marker: bool, trace_id: &str, version: u64, created_at: i64| {
        let payload = whalerein_proto::EventPayload {
            update: None,
            watch_closed: None,
            catalog_changed: Some(whalerein_proto::HostCatalogChanged { version }),
        };
        let aad = EventAad {
            host_id: "host",
            device_id: "device",
            channel_id: channel.channel_id(),
            created_at_unix_ms: created_at,
        };
        let frame = channel
            .seal_event(&aad, &payload.encode_to_vec())
            .expect("seal");
        EventEnvelope {
            host_id: "host".into(),
            device_id: "device".into(),
            channel_id: frame.channel_id,
            nonce: frame.nonce,
            ciphertext: frame.ciphertext,
            created_at_unix_ms: created_at,
            trace_id: trace_id.into(),
            relay_version: crate::access::transport::RELAY_EPOCH_V6,
            payload_reference: None,
            catalog_changed: marker,
        }
    };

    // The explicit marker classifies the event even when trace_id is an opaque
    // diagnostic value; a catalog event never enters ordinary fan-out.
    let marked = sealed(true, "trace-diagnostic-1", 7, 11);
    connection.fan_out(DeliveryClass::Control, &marked);
    assert_eq!(
        catalog_rx
            .try_recv()
            .expect("marked Control event is catalog changed"),
        ("host".to_owned(), 7)
    );
    assert!(subscriber.control.try_recv().is_err());

    // A pre-marker Host event carrying the old trace_id magic is ordinary
    // Control, not catalog changed: trace_id is never inspected for routing.
    let legacy = sealed(false, "catalog", 8, 12);
    connection.fan_out(DeliveryClass::Control, &legacy);
    assert!(
        catalog_rx.try_recv().is_err(),
        "trace_id must not classify a catalog event"
    );
    let queued = subscriber
        .control
        .try_recv()
        .expect("an unmarked Control event fans out normally");
    assert_eq!(queued.envelope, legacy);

    // The marker only classifies the Control delivery class. A live event that
    // carries it remains live and never reaches catalog invalidation.
    let live = sealed(true, "catalog", 9, 13);
    connection.fan_out(DeliveryClass::Live, &live);
    assert!(catalog_rx.try_recv().is_err());
    assert_eq!(
        subscriber.live.try_recv().expect("live event").envelope,
        live
    );
}

#[tokio::test]
async fn a_route_hook_stop_still_clears_the_running_handle() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    // Accept and immediately close: the transport disconnects without ever
    // subscribing, which is the reconnect window that schedules a route hook.
    let server = tokio::spawn(async move {
        loop {
            let Ok((stream, _)) = listener.accept().await else {
                return;
            };
            drop(stream);
        }
    });
    let connections = HostConnections::new();
    let mut input = input(Arc::new(Runtime::new()));
    input.settings = WsSettings::parse(&format!("ws://{addr}")).expect("settings");
    input.route_refresh = Some(Arc::new(|| Box::pin(async { true })));
    let connection = connections.connect(input);

    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while connection.is_running() {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the route hook left a zombie running handle"
        );
        tokio::time::sleep(Duration::from_millis(20)).await;
    }
    assert!(
        connections.running("host").is_none(),
        "the registry must not keep returning a stopped connection"
    );
    server.abort();
}

fn query_request(id: &str, ttl: Duration) -> HostRequest {
    HostRequest {
        request_id: id.into(),
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        channel_id: "chan-1".into(),
        expires_at_unix_ms: crate::util::now_unix_ms() + ttl.as_millis() as i64,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        kind: whalerein_proto::RequestKind::Query as i32,
        ..Default::default()
    }
}

async fn scripted_connection() -> (
    Arc<HostConnection>,
    crate::api::test_support::ScriptedWsServer,
) {
    let server = crate::api::test_support::ScriptedWsServer::start().await;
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

async fn wait_for_connections(server: &crate::api::test_support::ScriptedWsServer, count: u64) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while server.connections() < count {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {count} connections, got {}",
            server.connections()
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

async fn wait_for_state(connection: &HostConnection, state: ConnectionState) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while connection.snapshot().state != state {
        assert!(
            tokio::time::Instant::now() < deadline,
            "expected {state:?}, got {:?}",
            connection.snapshot().state
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
}

#[tokio::test]
async fn a_missed_reply_budget_retires_once_and_the_next_generation_serves() {
    let (connection, server) = scripted_connection().await;
    server.ignore_queries(1);
    let budget = QueryPolicy::Read {
        attempt_budget: Duration::from_millis(100),
    };
    let error = connection
        .query(
            &query_request("q-1", Duration::from_secs(2)),
            &Cancellation::new(),
            budget,
        )
        .await
        .expect_err("the ignored query must miss its reply budget");
    assert!(matches!(error, CoreError::Timeout));
    assert_eq!(connection.snapshot().state, ConnectionState::Reconnecting);

    wait_for_connections(&server, 2).await;
    wait_for_state(&connection, ConnectionState::Connected).await;
    let result = connection
        .query(
            &query_request("q-2", Duration::from_secs(5)),
            &Cancellation::new(),
            budget,
        )
        .await
        .expect("the replacement generation serves a new query");
    assert_eq!(result.request_id, "q-2");
    assert_eq!(server.connections(), 2);
    assert_eq!(server.seen_queries(), 2);
}

#[tokio::test]
async fn a_reply_inside_the_budget_does_not_retire_the_generation() {
    let (connection, server) = scripted_connection().await;
    server.query_delay(Duration::from_millis(50));
    let result = connection
        .query(
            &query_request("q-1", Duration::from_secs(2)),
            &Cancellation::new(),
            QueryPolicy::Read {
                attempt_budget: Duration::from_millis(500),
            },
        )
        .await
        .expect("the delayed reply is inside the budget");
    assert_eq!(result.request_id, "q-1");
    assert_eq!(server.connections(), 1);
    assert_eq!(connection.snapshot().state, ConnectionState::Connected);
}

#[tokio::test]
async fn a_deadline_truncated_read_does_not_retire_the_generation() {
    let (connection, server) = scripted_connection().await;
    server.ignore_queries(1);
    let error = connection
        .query(
            &query_request("q-1", Duration::from_millis(80)),
            &Cancellation::new(),
            QueryPolicy::Read {
                attempt_budget: Duration::from_secs(1),
            },
        )
        .await
        .expect_err("the final short attempt still times out");
    assert!(matches!(error, CoreError::Timeout));
    assert_eq!(server.connections(), 1);
    assert_eq!(connection.snapshot().state, ConnectionState::Connected);
}

#[tokio::test]
async fn a_caller_deadline_policy_never_retires_the_generation() {
    let (connection, server) = scripted_connection().await;
    server.ignore_queries(1);
    let error = connection
        .query(
            &query_request("q-1", Duration::from_millis(100)),
            &Cancellation::new(),
            QueryPolicy::CallerDeadline,
        )
        .await
        .expect_err("the wait deadline expires");
    assert!(matches!(error, CoreError::Timeout));
    assert_eq!(server.connections(), 1);
    assert_eq!(connection.snapshot().state, ConnectionState::Connected);
}

#[tokio::test]
async fn concurrent_budget_misses_retire_the_generation_once() {
    let (connection, server) = scripted_connection().await;
    server.ignore_queries(3);
    let budget = QueryPolicy::Read {
        attempt_budget: Duration::from_millis(100),
    };
    let mut tasks = Vec::new();
    for index in 0..3 {
        let connection = connection.clone();
        tasks.push(tokio::spawn(async move {
            connection
                .query(
                    &query_request(&format!("q-{index}"), Duration::from_secs(2)),
                    &Cancellation::new(),
                    budget,
                )
                .await
        }));
    }
    for task in tasks {
        assert!(task.await.expect("join").is_err());
    }
    wait_for_connections(&server, 2).await;
    wait_for_state(&connection, ConnectionState::Connected).await;
    assert_eq!(server.connections(), 2);
}

#[tokio::test]
async fn a_late_recycle_for_an_older_generation_is_ignored() {
    let (connection, server) = scripted_connection().await;
    let generation = connection.generation();
    connection.recycle_for(generation.saturating_sub(1), "reply_timeout");
    assert_eq!(connection.snapshot().state, ConnectionState::Connected);
    assert_eq!(server.connections(), 1);

    connection.recycle_for(generation, "reply_timeout");
    assert_eq!(connection.snapshot().state, ConnectionState::Reconnecting);
    wait_for_connections(&server, 2).await;
    wait_for_state(&connection, ConnectionState::Connected).await;
}

#[tokio::test]
async fn a_request_lane_transport_failure_reports_its_generation_for_recycling() {
    let (connection, server) = scripted_connection().await;
    server.close_on_command();
    let lane = connection.request_lane().expect("request lane");
    assert!(lane.is_ready());
    let request = HostRequest {
        request_id: "req-1".into(),
        command_id: "cmd-1".into(),
        host_id: "host-1".into(),
        device_id: "device-1".into(),
        channel_id: "chan-1".into(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        relay_version: crate::access::transport::RELAY_EPOCH_V6,
        kind: whalerein_proto::RequestKind::Command as i32,
        ..Default::default()
    };
    let error = lane
        .submit(&request)
        .await
        .expect_err("the peer closed before a receipt");
    assert!(error.is_retryable_transport());
    wait_for_connections(&server, 2).await;
    wait_for_state(&connection, ConnectionState::Connected).await;
}
