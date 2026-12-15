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
