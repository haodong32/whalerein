//! Unit tests for the Device WebSocket transport.

use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message;
use tokio::sync::mpsc;
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message as WsMessage;
use url::Url;
use whalerein_proto::{HostRequest, HostResult, RequestReceipt, RequestState};

use super::connection::*;
use super::frame::*;
use super::lanes::*;
use crate::access::transport;
use crate::access::AccessError;

#[test]
fn ws_settings_reject_zero_port_urls() {
    assert!(WsSettings::parse("wss://access.example.test:0/v1/ws").is_err());
    assert!(WsSettings::from_access_url("https://access.example.test:0").is_err());
    assert!(WsSettings::parse("wss://access.example.test/v1/ws").is_ok());
    assert!(WsSettings::from_access_url("https://access.example.test").is_ok());
}

#[test]
fn liveness_budgets_only_fire_on_a_half_open_channel() {
    // The tightened cadence: a ping every 15 s and a 45 s read budget.
    assert_eq!(DEFAULT_PING_INTERVAL, Duration::from_secs(15));
    assert_eq!(read_timeout(DEFAULT_PING_INTERVAL), Duration::from_secs(45));
    // Both budgets derive from the cadence so a custom interval stays
    // coherent. The read deadline is three intervals: strictly greater than
    // the two-interval gap one lost pong creates, so a single missed pong
    // can never end a healthy channel.
    assert_eq!(idle_timeout(DEFAULT_PING_INTERVAL), Duration::from_secs(45));
    for interval in [
        DEFAULT_PING_INTERVAL,
        Duration::from_millis(100),
        Duration::from_secs(5),
    ] {
        assert_eq!(read_timeout(interval), idle_timeout(interval));
        assert!(read_timeout(interval) > interval * 2);
    }
    // The settings constructors default to the tightened cadence.
    let settings = WsSettings::parse("wss://access.example.test/v1/ws").expect("settings");
    assert_eq!(settings.ping_interval, DEFAULT_PING_INTERVAL);
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn one_missed_pong_keeps_the_channel_and_a_dead_peer_is_dropped() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            stream,
            move |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("handshake");
        let started = tokio::time::Instant::now();
        let mut pings = 0_u32;
        while let Some(message) = ws.next().await {
            let Ok(WsMessage::Ping(payload)) = message else {
                continue;
            };
            pings += 1;
            // Answer only every second ping while the channel is healthy, so
            // each inbound gap is two ping intervals (one lost pong). A
            // 2 x ping deadline would fire at that gap; the 3 x ping deadline
            // must ride it out.
            if pings.is_multiple_of(2) && started.elapsed() < Duration::from_millis(500) {
                ws.send(WsMessage::Pong(payload)).await.expect("pong");
            }
            // After that the peer is dead and answers nothing.
            if started.elapsed() >= Duration::from_millis(500) {
                return;
            }
        }
    });

    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.ping_interval = Duration::from_millis(100);
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = Arc::clone(&stop);
    let (states, mut disconnected) = tokio::sync::mpsc::unbounded_channel();
    let runner = tokio::spawn(async move {
        client
            .run(
                move || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                move |event| {
                    if event == WsConnectionEvent::Disconnected {
                        let _ = states.send(());
                    }
                },
                None,
            )
            .await
    });

    // Healthy phase: at 100 ms pings a single missed pong leaves a 200 ms
    // gap, which must not end the channel.
    let healthy_until = tokio::time::Instant::now() + Duration::from_millis(450);
    while tokio::time::Instant::now() < healthy_until {
        if tokio::time::timeout(Duration::from_millis(50), disconnected.recv())
            .await
            .is_ok()
        {
            panic!("a single missed pong must not end a healthy channel");
        }
    }
    // Dead peer: silence for three intervals drops the channel.
    tokio::time::timeout(Duration::from_secs(3), disconnected.recv())
        .await
        .expect("a peer that stops answering must be dropped")
        .expect("disconnect notice");
    stop.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    let _ = server.await;
}

#[test]
fn ws_settings_reject_hostless_and_backslash_authorities() {
    for value in [
        "ws:///relay.example.test/v1/ws",
        "wss:///relay.example.test",
        "ws://\\relay.example.test/v1/ws",
        "ws://\\@evil.example/v1/ws",
        "wss://relay.example.test\\path",
        "wss://relay.example.test\t/v1/ws",
    ] {
        assert!(
            WsSettings::parse(value).is_err(),
            "accepted ambiguous WebSocket endpoint {value:?}"
        );
    }
    for value in [
        "https:///access.example.test",
        "https://\\access.example.test",
        "https://\\@evil.example",
        "https://access.example.test\\path",
        "https://access.example.test\t",
    ] {
        assert!(
            WsSettings::from_access_url(value).is_err(),
            "accepted ambiguous Access URL {value:?}"
        );
    }
    assert!(WsSettings::parse("wss://relay.example.test").is_ok());
    assert!(WsSettings::parse("ws://127.0.0.1:8443/v1/ws").is_ok());
    // Plaintext WebSocket follows the loopback rule of plain HTTP.
    for value in [
        "ws://relay.example.test:8443/v1/ws",
        "ws://192.168.1.20:8080/v1/ws",
        "http://access.example.test:8080",
    ] {
        assert!(
            WsSettings::parse(value).is_err(),
            "accepted a non-loopback plaintext WebSocket endpoint {value:?}"
        );
    }
    assert!(WsSettings::from_access_url("http://127.0.0.3:8080").is_ok());
}

/// A sink that never becomes ready, standing in for a peer that stopped
/// reading while the socket buffer is full.
struct StalledSink;

impl futures_util::Sink<WsMessage> for StalledSink {
    type Error = std::io::Error;

    fn poll_ready(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn start_send(self: std::pin::Pin<&mut Self>, _item: WsMessage) -> Result<(), Self::Error> {
        Ok(())
    }

    fn poll_flush(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Pending
    }

    fn poll_close(
        self: std::pin::Pin<&mut Self>,
        _cx: &mut std::task::Context<'_>,
    ) -> std::task::Poll<Result<(), Self::Error>> {
        std::task::Poll::Ready(Ok(()))
    }
}

#[tokio::test]
async fn stalled_peer_write_is_bounded_and_retryable() {
    let mut sink = StalledSink;
    let error = write_message(
        &mut sink,
        WsMessage::Binary(Vec::new().into()),
        Duration::from_millis(25),
    )
    .await
    .expect_err("a stalled peer must not block the write forever");
    assert!(
        error.is_retryable_transport(),
        "a stalled write must stay retryable so the client reconnects"
    );
}

#[test]
fn reply_statuses_split_terminal_from_retryable() {
    assert!(
        !reply_failure(true, Some(403), "terminal", LaneHint::default()).is_retryable_transport()
    );
    assert!(
        reply_failure(false, Some(503), "retryable", LaneHint::default()).is_retryable_transport()
    );
    assert!(status_reply(0).is_none());
    match status_reply(503) {
        Some(RequestLaneReply::Failure { terminal, .. }) => assert!(!terminal),
        _ => panic!("503 must be a retryable lane failure"),
    }
    for code in [403u32, 404, 409] {
        match status_reply(code) {
            Some(RequestLaneReply::Failure { terminal, .. }) => assert!(terminal),
            _ => panic!("{code} must be a terminal lane failure"),
        }
    }
}

fn close(code: u16) -> Option<CloseFrame> {
    Some(CloseFrame {
        code: CloseCode::Library(code),
        reason: "".into(),
    })
}

#[test]
fn close_codes_separate_terminal_revocation_from_retries() {
    assert!(matches!(
        close_outcome(close(4403), true),
        Outcome::Terminal(_)
    ));
    for code in [4401u16, 4402, 4408, 4410, 1006] {
        match close_outcome(close(code), true) {
            Outcome::Disconnected { stable: true, .. } => {}
            _ => panic!("close {code} was terminal or unstable"),
        }
    }
    let permit = close_outcome(close(4401), false);
    match permit {
        Outcome::Disconnected { reason, stable, .. } => {
            assert_eq!(reason, "permit_expired");
            assert!(!stable);
        }
        _ => panic!("permit expiry must be retryable"),
    }
    let slow = close_outcome(close(4408), true);
    match slow {
        Outcome::Disconnected { reason, .. } => assert_eq!(reason, "slow_consumer"),
        _ => panic!("slow consumer must be retryable"),
    }
    let quota = close_outcome(close(4410), true);
    match quota {
        Outcome::Disconnected { reason, .. } => assert_eq!(reason, "quota_exhausted"),
        _ => panic!("quota block must stay retryable and distinct from revocation"),
    }
}

#[test]
fn only_a_session_past_the_stability_threshold_resets_backoff() {
    let now = tokio::time::Instant::now();
    assert!(!session_is_stable(now, false));
    assert!(!session_is_stable(now, true));
    let just_connected = now.checked_sub(Duration::from_secs(2)).expect("instant");
    assert!(
        !session_is_stable(just_connected, true),
        "a healthy signal inside the minimum window must not reset backoff"
    );
    let healthy = now
        .checked_sub(STABLE_HEALTHY_MIN + Duration::from_secs(1))
        .expect("instant");
    assert!(session_is_stable(healthy, true));
    assert!(!session_is_stable(healthy, false));
    let settled = now
        .checked_sub(STABLE_CONNECTION - Duration::from_secs(1))
        .expect("instant");
    assert!(
        !session_is_stable(settled, false),
        "an accept-then-close session must keep escalating"
    );
    let long_lived = now
        .checked_sub(STABLE_CONNECTION + Duration::from_secs(1))
        .expect("instant");
    assert!(session_is_stable(long_lived, false));
}

#[tokio::test]
async fn queries_fail_fast_after_the_connection_closes() {
    let (outbound, receiver) = mpsc::channel(4);
    let publisher = QueryPublisher {
        outbound,
        query_channel: "host/host/device/device/query".to_owned(),
        frame_bytes: 1 << 20,
    };
    drop(receiver);
    let request = HostRequest {
        request_id: "request".to_owned(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        ..HostRequest::default()
    };
    // A closed connection drops its receiver, so queued frames are gone and
    // a late publish fails immediately instead of being retained.
    assert!(publisher.publish(&request).await.is_err());
}

#[test]
fn permit_rejections_fail_closed_after_the_cap() {
    assert_eq!(next_permit_rejection(0, true), Some(1));
    assert_eq!(next_permit_rejection(1, true), Some(2));
    assert_eq!(
        next_permit_rejection(2, true),
        None,
        "three consecutive rejections must end the loop"
    );
    assert_eq!(
        next_permit_rejection(0, false),
        None,
        "no fresh permit must fail closed immediately"
    );
}

fn test_settings() -> WsSettings {
    WsSettings::parse("wss://access.test/v1/ws").expect("settings")
}

#[test]
fn handshake_binds_host_id_for_server_auto_subscription() {
    let client = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host-1",
        "device-1",
        "token",
        Arc::default(),
    );
    let request = client.authenticated_request("token").expect("request");
    assert_eq!(request.uri().path(), "/v1/ws");
    assert_eq!(request.uri().query(), Some("host_id=host-1"));
}

#[tokio::test]
async fn request_waiter_matches_only_its_generation_lane_and_request() {
    let waiters = RequestWaiters::default();
    let (guard, mut receiver) = waiters
        .register(7, "req-1", RequestLane::Receipt)
        .expect("register");
    // Wrong generation, wrong lane and wrong request must not complete it.
    waiters.dispatch(
        6,
        RequestLane::Receipt,
        "req-1",
        RequestLaneReply::Receipt(RequestReceipt::default()),
    );
    waiters.dispatch(
        7,
        RequestLane::State,
        "req-1",
        RequestLaneReply::State(RequestState::default()),
    );
    waiters.dispatch(
        7,
        RequestLane::Receipt,
        "req-2",
        RequestLaneReply::Receipt(RequestReceipt::default()),
    );
    assert!(receiver.try_recv().is_err(), "a foreign reply completed it");
    waiters.dispatch(
        7,
        RequestLane::Receipt,
        "req-1",
        RequestLaneReply::Receipt(RequestReceipt {
            request_id: "req-1".to_owned(),
            ..RequestReceipt::default()
        }),
    );
    match receiver.try_recv() {
        Ok(Ok(RequestLaneReply::Receipt(receipt))) => assert_eq!(receipt.request_id, "req-1"),
        other => panic!("matching reply did not complete the waiter: {other:?}"),
    }
    drop(guard);
}

fn request_client() -> (DeviceWsClient, mpsc::Receiver<Frame>) {
    let client = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "token",
        Arc::default(),
    );
    let (outbound, receiver) = mpsc::channel(8);
    client.request_slot.set(RequestHandle {
        outbound,
        generation: 3,
        frame_bytes: MAX_FRAME_BYTES as u64,
    });
    (client, receiver)
}

fn command_request(request_id: &str) -> HostRequest {
    HostRequest {
        request_id: request_id.to_owned(),
        host_id: "host".to_owned(),
        device_id: "device".to_owned(),
        kind: whalerein_proto::RequestKind::Command as i32,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        ..HostRequest::default()
    }
}

#[tokio::test]
async fn submit_request_ws_completes_on_a_matching_receipt() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    let task = tokio::spawn(async move {
        let frame = outbound.recv().await.expect("command frame");
        assert_eq!(frame.channel, device_command_channel("host", "device"));
        assert_eq!(frame.correlation, b"req-1".to_vec());
        assert_eq!(frame.kind, Some(FrameType::Publish));
        requests.dispatch(
            3,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt {
                request_id: "req-1".to_owned(),
                status: whalerein_proto::OnlineStatus::Received as i32,
                ..RequestReceipt::default()
            }),
        );
    });
    let receipt = client
        .submit_request_ws(&command_request("req-1"))
        .await
        .expect("receipt");
    assert_eq!(receipt.request_id, "req-1");
    task.await.expect("server task");
}

#[tokio::test]
async fn submit_request_ws_maps_a_bodyless_rejected_receipt_to_a_forbidden_error() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    tokio::spawn(async move {
        let _ = outbound.recv().await;
        requests.dispatch(
            3,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt {
                request_id: "req-1".to_owned(),
                status: whalerein_proto::OnlineStatus::Rejected as i32,
                ..RequestReceipt::default()
            }),
        );
    });
    let error = client
        .submit_request_ws(&command_request("req-1"))
        .await
        .expect_err("rejected receipt must fail");
    assert_eq!(error.status, Some(403));
    assert_eq!(error.code, Some(whalerein_proto::ErrorCode::Forbidden));
}

#[tokio::test]
async fn submit_request_ws_returns_a_rejected_duplicate_receipt_for_recovery() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    tokio::spawn(async move {
        let _ = outbound.recv().await;
        requests.dispatch(
            3,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Receipt(RequestReceipt {
                request_id: "req-1".to_owned(),
                command_id: "cmd-1".to_owned(),
                status: whalerein_proto::OnlineStatus::Rejected as i32,
                ..RequestReceipt::default()
            }),
        );
    });
    let mut request = command_request("req-1");
    request.command_id = "cmd-1".to_owned();
    let receipt = client
        .submit_request_ws(&request)
        .await
        .expect("a rejection naming the durable command must reach the command layer");
    assert_eq!(
        receipt.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(receipt.command_id, "cmd-1");
    assert_eq!(receipt.request_id, "req-1");
}

#[tokio::test]
async fn submit_request_ws_fails_fast_on_rejected_ack() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    tokio::spawn(async move {
        let published = outbound.recv().await.expect("command frame");
        let request_id = String::from_utf8(published.correlation).expect("request id");
        requests.fail_request(
            3,
            &request_id,
            AccessError {
                code: Some(whalerein_proto::ErrorCode::Unauthorized),
                ..AccessError::protocol("Access refused the WebSocket publish")
            },
        );
    });
    let error = client
        .submit_request_ws(&command_request("req-ack-err"))
        .await
        .expect_err("rejected ack must fail fast");
    assert_eq!(error.code, Some(whalerein_proto::ErrorCode::Unauthorized));
}

#[tokio::test]
async fn a_rejected_publish_ack_maps_wire_code_one_to_forbidden() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let _ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("ws accept");
        tokio::time::sleep(Duration::from_secs(1)).await;
    });
    let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let (mut sink, _stream) = ws_stream.split();

    let (client, _outbound) = request_client();
    let (guard, mut waiter) = client
        .requests
        .register(3, "req-ack-wire", RequestLane::Receipt)
        .expect("register waiter");
    let ack = Frame {
        kind: Some(FrameType::Ack),
        error_code: 1,
        correlation: b"req-ack-wire".to_vec(),
        ..Frame::default()
    };
    let outcome = client
        .handle_frame(
            ack,
            3,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut sink,
        )
        .await;
    assert!(matches!(outcome, FrameOutcome::Continue));
    match waiter.try_recv() {
        Ok(Err(error)) => assert_eq!(
            error.code,
            Some(whalerein_proto::ErrorCode::Forbidden),
            "Access ACK code 1 is forbidden"
        ),
        other => panic!("expected a forbidden ACK failure, got {other:?}"),
    }
    drop(guard);
    server.abort();
}

#[tokio::test]
async fn submit_request_ws_preserves_a_retryable_receipt_failure() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    tokio::spawn(async move {
        let _ = outbound.recv().await.expect("command frame");
        requests.dispatch(
            3,
            RequestLane::Receipt,
            "req-1",
            RequestLaneReply::Failure {
                terminal: false,
                status: Some(503),
                detail: "temporarily unavailable",
                hint: LaneHint::default(),
            },
        );
    });
    let error = client
        .submit_request_ws(&command_request("req-1"))
        .await
        .expect_err("retryable receipt failure must fail the submission");
    assert!(
        error.is_retryable_transport(),
        "a 503 receipt reply must stay retryable, got {error:?}"
    );
}

#[tokio::test]
async fn read_request_ws_preserves_terminal_application_statuses() {
    for (wire, expected) in [
        (403u32, whalerein_proto::ErrorCode::Forbidden),
        (404, whalerein_proto::ErrorCode::NotFound),
        (409, whalerein_proto::ErrorCode::Conflict),
    ] {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        let task = tokio::spawn(async move {
            let _ = outbound.recv().await.expect("read frame");
            let failure = status_reply(wire).expect("terminal lane status");
            requests.dispatch(3, RequestLane::State, "req-1", failure);
        });
        let error = client
            .read_request_ws("req-1")
            .await
            .expect_err("an application status must fail the read");
        assert_eq!(error.status, Some(wire as u16), "wire status {wire}");
        assert_eq!(error.code, Some(expected), "wire status {wire}");
        let _ = task.await;
    }
}

#[tokio::test]
async fn a_receipt_error_frame_fails_the_pending_submission_retryably() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let _ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("ws accept");
        tokio::time::sleep(Duration::from_secs(1)).await;
    });
    let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let (mut sink, _stream) = ws_stream.split();

    let (client, _outbound) = request_client();
    let (guard, mut waiter) = client
        .requests
        .register(3, "req-receipt-503", RequestLane::Receipt)
        .expect("register waiter");
    let frame = Frame {
        kind: Some(FrameType::Deliver),
        flags: FLAG_RELIABLE,
        message_id: 7,
        error_code: 503,
        channel: client.receipt_channel(),
        correlation: b"req-receipt-503".to_vec(),
        ..Frame::default()
    };
    let outcome = client
        .handle_frame(
            frame,
            3,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut sink,
        )
        .await;
    assert!(matches!(outcome, FrameOutcome::Continue));
    match waiter.try_recv() {
        Ok(Ok(RequestLaneReply::Failure { terminal, .. })) => {
            assert!(!terminal, "a 503 receipt status must be retryable")
        }
        other => panic!("expected a retryable receipt failure, got {other:?}"),
    }
    drop(guard);
    server.abort();
}

#[tokio::test]
async fn read_and_heartbeat_round_trips_use_their_own_lanes() {
    let (client, mut outbound) = request_client();
    let requests = client.requests.clone();
    tokio::spawn(async move {
        let read = outbound.recv().await.expect("read frame");
        assert_eq!(read.channel, device_read_channel("host", "device"));
        requests.dispatch(
            3,
            RequestLane::State,
            "req-1",
            RequestLaneReply::State(RequestState {
                request_id: "req-1".to_owned(),
                ..RequestState::default()
            }),
        );
        let heartbeat = outbound.recv().await.expect("heartbeat frame");
        assert_eq!(
            heartbeat.channel,
            device_heartbeat_channel("host", "device")
        );
        requests.dispatch(
            3,
            RequestLane::HeartbeatAck,
            "req-1",
            RequestLaneReply::HeartbeatAck,
        );
    });
    let state = client.read_request_ws("req-1").await.expect("state");
    assert_eq!(state.request_id, "req-1");
    client
        .heartbeat_request_ws("req-1")
        .await
        .expect("heartbeat ack");
}

#[tokio::test]
async fn request_lane_call_times_out_and_fails_closed() {
    let (client, _outbound) = request_client();
    let error = client
        .request_lane_call(
            RequestLane::State,
            device_read_channel("host", "device"),
            "req-1",
            Vec::new(),
            0,
            Duration::from_millis(10),
        )
        .await
        .expect_err("no reply must time out");
    assert_eq!(error.kind, super::super::AccessErrorKind::WaitTimeout);
    assert!(
        error.is_retryable_transport(),
        "an RPC reply timeout is retryable inside the command budget"
    );
}

#[test]
fn request_lane_faults_report_the_attempt_generation_and_reason() {
    let (client, _outbound) = request_client();
    let reports = Arc::new(Mutex::new(Vec::new()));
    let sink = Arc::clone(&reports);
    let lane = RequestLaneClient::with_fault_reporter(
        Arc::new(client),
        Arc::new(move |generation, reason| {
            sink.lock().expect("reports").push((generation, reason));
        }),
    );
    lane.report_failure(
        Some(3),
        &Err::<(), _>(AccessError::wait_timeout("timed out")),
    );
    lane.report_failure(Some(3), &Err::<(), _>(AccessError::transport("closed")));
    lane.report_failure(Some(3), &Err::<(), _>(AccessError::protocol("rejected")));
    lane.report_failure(None, &Err::<(), _>(AccessError::wait_timeout("timed out")));
    assert_eq!(
        *reports.lock().expect("reports"),
        vec![(3, "reply_timeout"), (3, "transport_error")]
    );
}

#[tokio::test]
async fn concurrent_waiters_for_the_same_lane_share_one_reply() {
    let waiters = RequestWaiters::default();
    let (_first, mut first) = waiters
        .register(3, "req-1", RequestLane::Receipt)
        .expect("register");
    let (_second, mut second) = waiters
        .register(3, "req-1", RequestLane::Receipt)
        .expect("register");
    // A different lane or generation is a distinct call and stays legal.
    let (_state, mut state) = waiters
        .register(3, "req-1", RequestLane::State)
        .expect("register");
    waiters.dispatch(
        3,
        RequestLane::Receipt,
        "req-1",
        RequestLaneReply::Receipt(RequestReceipt {
            request_id: "req-1".to_owned(),
            ..RequestReceipt::default()
        }),
    );
    for receiver in [&mut first, &mut second] {
        match receiver.try_recv() {
            Ok(Ok(RequestLaneReply::Receipt(receipt))) => {
                assert_eq!(receipt.request_id, "req-1")
            }
            other => panic!("shared waiter did not receive the reply: {other:?}"),
        }
    }
    assert!(
        state.try_recv().is_err(),
        "a receipt must not complete the state waiter"
    );
}

#[tokio::test]
async fn pending_calls_fail_retryable_after_a_disconnect() {
    let waiters = RequestWaiters::default();
    let (guard, mut receiver) = waiters
        .register(3, "req-1", RequestLane::Receipt)
        .expect("register");
    waiters.fail_all(&|| AccessError::transport("the WebSocket request lane disconnected"));
    match receiver.try_recv() {
        Ok(Err(error)) => {
            assert!(
                error.is_retryable_transport(),
                "disconnect must stay retryable"
            )
        }
        other => panic!("pending call did not fail: {other:?}"),
    }
    drop(guard);
}

#[tokio::test]
async fn permit_refresh_replaces_the_presented_token() {
    let client = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "stale",
        Arc::default(),
    );
    assert_eq!(
        client.refresh_permit().await,
        PermitRefresh::Pending,
        "no callback leaves the permit pending"
    );
    assert_eq!(client.current_token(), "stale");

    let refreshed = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "stale",
        Arc::default(),
    )
    .with_permit_refresh(Arc::new(|| {
        Box::pin(async {
            PermitRefresh::Fresh {
                token: "fresh".to_owned(),
                expires_at: 1_000,
            }
        })
    }));
    assert_eq!(
        refreshed.refresh_permit().await,
        PermitRefresh::Fresh {
            token: "fresh".to_owned(),
            expires_at: 1_000,
        }
    );
    assert_eq!(refreshed.current_token(), "fresh");
    assert_eq!(refreshed.permit_expiry(), Some(1_000));
    assert_eq!(
        refreshed.refresh_permit().await,
        PermitRefresh::Pending,
        "an unchanged permit must not be presented again"
    );

    let rejected = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "stale",
        Arc::default(),
    )
    .with_permit_refresh(Arc::new(|| Box::pin(async { PermitRefresh::Rejected })));
    assert_eq!(rejected.refresh_permit().await, PermitRefresh::Rejected);
    assert_eq!(rejected.current_token(), "stale");

    let empty = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "stale",
        Arc::default(),
    )
    .with_permit_refresh(Arc::new(|| {
        Box::pin(async {
            PermitRefresh::Fresh {
                token: String::new(),
                expires_at: 1_000,
            }
        })
    }));
    assert_eq!(empty.refresh_permit().await, PermitRefresh::Pending);
    assert_eq!(
        empty.current_token(),
        "stale",
        "an empty permit replaced a live one"
    );
}

#[test]
fn renewal_starts_when_a_third_of_the_ttl_remains() {
    assert_eq!(
        permit_renew_delay(1_300, 1_000),
        Duration::from_secs(200),
        "a five-minute permit starts renewal with 100 s left"
    );
    assert_eq!(
        permit_renew_delay(1_030, 1_000),
        Duration::from_secs(20),
        "a short permit keeps a proportional lead"
    );
    assert_eq!(
        permit_renew_delay(1_000, 1_000),
        Duration::from_secs(1),
        "an already expiring permit retries without a zero-delay spin"
    );
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn a_rejected_permit_reconnects_with_the_renewed_permit() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let (auth_tx, auth_rx) = tokio::sync::oneshot::channel();
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("first accept");
        let mut first = tokio_tungstenite::accept_hdr_async(
            stream,
            |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("first handshake");
        // The idle permit expires and Access rejects it with 4401.
        first
            .close(Some(CloseFrame {
                code: CloseCode::Library(4401),
                reason: "permit expired".into(),
            }))
            .await
            .expect("close");
        drop(first);

        let (stream, _) = listener.accept().await.expect("second accept");
        let mut auth_tx = Some(auth_tx);
        let _second = tokio_tungstenite::accept_hdr_async(
            stream,
            move |request: &Request, mut response: Response| {
                if let Some(auth_tx) = auth_tx.take() {
                    let header = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_owned();
                    let _ = auth_tx.send(header);
                }
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("second handshake");
        // Keep the renewed connection open until the client stops.
        std::future::pending::<()>().await;
    });

    let now = crate::util::now_unix_ms() as u64 / 1_000;
    let calls = Arc::new(AtomicU64::new(0));
    let calls_for_refresh = calls.clone();
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.ping_interval = Duration::from_millis(100);
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-1", Arc::default())
            .with_permit_expiry(now + 120)
            .with_permit_refresh(Arc::new(move || {
                let calls = calls_for_refresh.clone();
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        PermitRefresh::Fresh {
                            token: "permit-2".to_owned(),
                            expires_at: now + 240,
                        }
                    } else {
                        // The shared policy has no newer permit yet; the client
                        // must keep retrying instead of failing closed.
                        PermitRefresh::Pending
                    }
                })
            }));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = stop.clone();
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| (),
                None,
            )
            .await
    });

    let authorization = tokio::time::timeout(Duration::from_secs(5), auth_rx)
        .await
        .expect("the rejected connection must reconnect")
        .expect("authorization header");
    assert_eq!(
        authorization, "Bearer permit-2",
        "the reconnect must present the renewed permit"
    );
    stop.store(true, Ordering::SeqCst);
    let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("client stops")
        .expect("runner task");
    assert!(
        outcome.is_ok(),
        "one rejection with a fresh permit followed by success is not terminal"
    );
    server.abort();
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn an_idle_connection_renews_and_reauthenticates_without_reconnecting() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        let callback = |_request: &Request, mut response: Response| {
            response.headers_mut().insert(
                "sec-websocket-protocol",
                tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
            );
            Ok::<Response, ErrorResponse>(response)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
            .await
            .expect("ws accept");
        loop {
            match ws.next().await {
                Some(Ok(WsMessage::Binary(bytes))) => {
                    let frame = Frame::decode(&bytes).expect("decode client frame");
                    if frame.kind == Some(FrameType::Reauth) && frame.body == b"permit-2" {
                        return frame.body;
                    }
                }
                Some(Ok(WsMessage::Ping(payload))) => {
                    let _ = ws.send(WsMessage::Pong(payload)).await;
                }
                Some(Ok(_)) => {}
                Some(Err(_)) | None => return Vec::new(),
            }
        }
    });

    let now = crate::util::now_unix_ms() as u64 / 1_000;
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.ping_interval = Duration::from_millis(100);
    let client = Arc::new(
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-1", Arc::default())
            .with_permit_expiry(now + 2)
            .with_permit_refresh(Arc::new(move || {
                Box::pin(async move {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: now + 120,
                    }
                })
            })),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = stop.clone();
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| (),
                None,
            )
            .await
    });

    let reauth = tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("the idle connection must renew its permit")
        .expect("server");
    assert_eq!(
        reauth, b"permit-2",
        "the renewed permit must be presented in-band"
    );
    stop.store(true, Ordering::SeqCst);
    let outcome = tokio::time::timeout(Duration::from_secs(5), runner)
        .await
        .expect("client stops")
        .expect("runner task");
    assert!(outcome.is_ok(), "an idle renewal must not end the session");
}

#[tokio::test]
async fn reliable_state_error_and_expired_reply_still_send_ack() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("ws accept");
        let mut acked = Vec::new();
        for _ in 0..2 {
            let msg = ws.next().await.expect("ack msg").expect("ws ok");
            if let WsMessage::Binary(bytes) = msg {
                let frame = Frame::decode(&bytes).expect("decode ack");
                assert_eq!(frame.kind, Some(FrameType::Ack));
                acked.push(frame.message_id);
            }
        }
        acked
    });

    let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let (mut sink, _stream) = ws_stream.split();
    let client = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "token",
        Arc::default(),
    );

    // 1. Reliable state error reply (e.g. 404) must still ACK message_id=41.
    let state_err = Frame {
        kind: Some(FrameType::Deliver),
        flags: FLAG_RELIABLE,
        message_id: 41,
        error_code: 404,
        channel: client.state_channel(),
        correlation: b"req-404".to_vec(),
        ..Frame::default()
    };
    let out = client
        .handle_frame(
            state_err,
            1,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut sink,
        )
        .await;
    assert!(matches!(out, FrameOutcome::Continue));

    // 2. Reliable expired query reply must still ACK message_id=42.
    let expired_result = HostResult {
        request_id: "req-exp".to_owned(),
        host_id: "host".to_owned(),
        status: whalerein_proto::OnlineStatus::Succeeded as i32,
        protocol_version: 1,
        relay_version: transport::RELAY_EPOCH_V6,
        ..HostResult::default()
    };
    let expired_reply = Frame {
        kind: Some(FrameType::Deliver),
        flags: FLAG_RELIABLE,
        message_id: 42,
        deadline_unix_ms: 1,
        channel: client.reply_channel(),
        correlation: b"req-exp".to_vec(),
        body: expired_result.encode_to_vec(),
        ..Frame::default()
    };
    let out = client
        .handle_frame(
            expired_reply,
            1,
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut |_| panic!("expired reply must not invoke on_reply"),
            &mut sink,
        )
        .await;
    assert!(matches!(out, FrameOutcome::Continue));

    let acked = server.await.expect("server");
    assert_eq!(acked, vec![41, 42]);
}

#[test]
fn the_upgrade_must_echo_the_whalerein_subprotocol() {
    let response = |protocol: Option<&'static str>| {
        let mut builder = tokio_tungstenite::tungstenite::http::Response::builder().status(101);
        if let Some(protocol) = protocol {
            builder = builder.header("sec-websocket-protocol", protocol);
        }
        builder.body(()).expect("response")
    };
    assert!(verify_subprotocol(&response(Some(WS_SUBPROTOCOL))).is_ok());
    let wrong = verify_subprotocol(&response(Some("chat")))
        .expect_err("a foreign subprotocol must be refused");
    assert_eq!(
        wrong.code,
        Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
        "a missing contract must fail closed, not reconnect forever"
    );
    assert!(
        verify_subprotocol(&response(None)).is_err(),
        "an Access node that does not negotiate whalerein.v1 is incompatible"
    );
}

#[test]
fn missing_websocket_endpoint_refusals_stay_retryable_until_repeated() {
    let http_error = |status: u16| {
        let response: tokio_tungstenite::tungstenite::http::Response<Option<Vec<u8>>> =
            tokio_tungstenite::tungstenite::http::Response::builder()
                .status(status)
                .body(None)
                .expect("response");
        tokio_tungstenite::tungstenite::Error::Http(Box::new(response))
    };
    for status in [404u16, 405, 426] {
        let error = handshake_error(&http_error(status));
        assert_eq!(error.status, Some(status));
        assert!(
            !is_terminal_handshake(&error),
            "HTTP {status} must stay retryable while a rolling deploy replaces the endpoint"
        );
        assert!(
            is_endpoint_refusal(&error),
            "HTTP {status} must count as an endpoint refusal"
        );
    }
    for refusals in 1..MAX_ENDPOINT_REFUSALS {
        assert_eq!(
            next_endpoint_refusal(refusals - 1),
            Some(refusals),
            "refusal {refusals} of {MAX_ENDPOINT_REFUSALS} must stay retryable"
        );
    }
    assert_eq!(
        next_endpoint_refusal(MAX_ENDPOINT_REFUSALS - 1),
        None,
        "the bound must end the reconnect loop"
    );
    let incompatible = endpoint_incompatible(&handshake_error(&http_error(426)));
    assert_eq!(
        incompatible.code,
        Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible)
    );
    assert!(
        is_terminal_handshake(&incompatible),
        "a repeated refusal must be terminal for Core"
    );
    assert!(
        incompatible.message.contains("upgrade Access"),
        "the terminal refusal must stay actionable: {}",
        incompatible.message
    );
    let transient = handshake_error(&http_error(503));
    assert!(
        !is_terminal_handshake(&transient),
        "a temporary Access outage stays retryable"
    );
    assert!(!is_endpoint_refusal(&transient));
    let quota = handshake_error(&http_error(429));
    assert_eq!(quota.status, Some(429));
    assert!(
        !is_terminal_handshake(&quota),
        "a quota-blocked handshake must stay retryable until the reset"
    );
    assert!(!is_endpoint_refusal(&quota));
    let credential = handshake_error(&http_error(403));
    assert!(
        is_terminal_handshake(&credential),
        "a 403 handshake stays a terminal credential rejection"
    );
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn endpoint_refusals_reconnect_until_the_access_endpoint_appears() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_accepted = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        // The old Access node still answers the upgrade path with 404.
        for _ in 0..2 {
            let (stream, _) = listener.accept().await.expect("old node accept");
            server_accepted.fetch_add(1, Ordering::SeqCst);
            let refused = tokio_tungstenite::accept_hdr_async(
                stream,
                |_request: &Request, _response: Response| {
                    let refusal = tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(404)
                        .body(Some("no such endpoint".to_owned()))
                        .expect("refusal");
                    Err(refusal)
                },
            )
            .await;
            assert!(refused.is_err(), "the old node must refuse the upgrade");
        }

        // The rolling deploy finishes and the new endpoint accepts.
        let (stream, _) = listener.accept().await.expect("new node accept");
        server_accepted.fetch_add(1, Ordering::SeqCst);
        let stream = tokio_tungstenite::accept_hdr_async(
            stream,
            |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    WS_SUBPROTOCOL.parse().expect("subprotocol"),
                );
                Ok(response)
            },
        )
        .await
        .expect("the new endpoint must accept");
        let (_tx, mut rx) = stream.split();
        let _ = rx.next().await;
    });

    let mut settings = test_settings();
    settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
    let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let subscribed_check = Arc::clone(&subscribed);
    let result = client
        .run(
            || subscribed_check.load(Ordering::SeqCst),
            |_| true,
            |_| true,
            |_| true,
            |_| true,
            |event| {
                if matches!(event, WsConnectionEvent::Subscribed { .. }) {
                    subscribed.store(true, Ordering::SeqCst);
                }
            },
            None,
        )
        .await;
    assert!(
        result.is_ok(),
        "two endpoint refusals must not stop the reconnect loop: {result:?}"
    );
    assert!(
        subscribed.load(Ordering::SeqCst),
        "the client must connect once the deployed endpoint appears"
    );
    assert_eq!(accepted.load(Ordering::SeqCst), 3);
    server.await.expect("server task");
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn repeated_endpoint_refusals_become_a_terminal_upgrade_error() {
    use tokio_tungstenite::tungstenite::handshake::server::{Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let accepted = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let server_accepted = Arc::clone(&accepted);
    let server = tokio::spawn(async move {
        for status in [404u16, 405, 426] {
            let (stream, _) = listener.accept().await.expect("accept");
            server_accepted.fetch_add(1, Ordering::SeqCst);
            let refused = tokio_tungstenite::accept_hdr_async(
                stream,
                move |_request: &Request, _response: Response| {
                    let refusal = tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(status)
                        .body(Some("no such endpoint".to_owned()))
                        .expect("refusal");
                    Err(refusal)
                },
            )
            .await;
            assert!(refused.is_err(), "the endpoint must stay refused");
        }
    });

    let mut settings = test_settings();
    settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
    let error = client
        .run(
            || false,
            |_| true,
            |_| true,
            |_| true,
            |_| true,
            |_| {},
            None,
        )
        .await
        .expect_err("repeated refusals must stop the reconnect loop");
    assert_eq!(
        error.code,
        Some(whalerein_proto::ErrorCode::ProtocolVersionIncompatible),
        "the bound must surface the protocol upgrade error"
    );
    assert!(
        error.message.contains("upgrade Access"),
        "the user-visible message must name the upgrade: {}",
        error.message
    );
    assert_eq!(
        accepted.load(Ordering::SeqCst),
        MAX_ENDPOINT_REFUSALS as usize,
        "the client must stop after the documented retry bound"
    );
    server.await.expect("server task");
}

#[test]
fn a_negative_wire_deadline_decodes_as_no_deadline() {
    let wire = whalerein_proto::WsFrame {
        r#type: FrameType::Deliver as i32,
        deadline_unix_ms: -1,
        ..whalerein_proto::WsFrame::default()
    };
    let frame = Frame::decode(&wire.encode_to_vec()).expect("decode");
    assert_eq!(
        frame.deadline_unix_ms, 0,
        "a negative deadline must not become a near-infinite u64"
    );
}

#[test]
fn an_unknown_frame_type_keeps_the_identity_needed_to_acknowledge_it() {
    let unknown_type = whalerein_proto::WsFrame {
        r#type: 99,
        flags: u32::from(FLAG_RELIABLE),
        message_id: 7,
        ..whalerein_proto::WsFrame::default()
    };
    let bytes = unknown_type.encode_to_vec();
    assert!(Frame::decode(&bytes).is_err());
    assert_eq!(ack_target_for_undecodable(&bytes), Some((7, true)));

    // An unknown flag bit with no reliable bit needs no acknowledgement.
    let unknown_flag = whalerein_proto::WsFrame {
        r#type: FrameType::Deliver as i32,
        flags: 0x2,
        message_id: 8,
        ..whalerein_proto::WsFrame::default()
    };
    let bytes = unknown_flag.encode_to_vec();
    assert!(Frame::decode(&bytes).is_err());
    assert_eq!(ack_target_for_undecodable(&bytes), Some((8, false)));

    // A frame that is not a canonical WsFrame carries no identity.
    assert_eq!(ack_target_for_undecodable(&[0xff, 0x00, 0xff]), None);
}

#[tokio::test]
async fn a_corrupt_reliable_delivery_is_acknowledged_and_dropped() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("ws accept");
        let msg = ws.next().await.expect("ack msg").expect("ws ok");
        let WsMessage::Binary(bytes) = msg else {
            panic!("expected a binary acknowledgement")
        };
        Frame::decode(&bytes).expect("decode ack").message_id
    });

    let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let (mut sink, _stream) = ws_stream.split();
    let client = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "token",
        Arc::default(),
    );
    let corrupt = Frame {
        kind: Some(FrameType::Deliver),
        flags: FLAG_RELIABLE,
        message_id: 43,
        channel: client.event_channel(),
        body: b"not a protobuf envelope".to_vec(),
        ..Frame::default()
    };
    let out = client
        .handle_frame(
            corrupt,
            1,
            &mut |_| panic!("a corrupt envelope must not reach the observer"),
            &mut |_| true,
            &mut |_| true,
            &mut |_| true,
            &mut sink,
        )
        .await;
    assert!(
        matches!(out, FrameOutcome::Continue),
        "one corrupt frame must not terminate the session"
    );
    assert_eq!(server.await.expect("server"), 43);
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn presence_frames_emit_state_events_and_ack_only_reliable_ones() {
    use futures_util::{SinkExt, StreamExt};
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};
    use tokio_tungstenite::tungstenite::Message as WsMessage;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let mut ws = tokio_tungstenite::accept_hdr_async(
            tcp,
            |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("ws accept");
        for (message_id, body, reliable) in [
            // A two-byte body is not a presence snapshot: a reliable frame
            // is still acknowledged so Access releases its pending slot.
            (40u64, vec![1u8, 0], true),
            // An unknown snapshot value is forward-compatible noise.
            (41, vec![2u8], true),
            // A reliable offline transition and a best-effort online one.
            (42, vec![0u8], true),
            (43, vec![1u8], false),
        ] {
            let frame = Frame {
                kind: Some(FrameType::Deliver),
                flags: if reliable { FLAG_RELIABLE } else { 0 },
                message_id,
                channel: presence_channel("host"),
                body,
                ..Frame::default()
            };
            ws.send(WsMessage::Binary(frame.encode().expect("presence").into()))
                .await
                .expect("send presence");
        }
        // Every reliable presence frame owes an acknowledgement, including
        // the ones whose body this build drops.
        tokio::time::timeout(Duration::from_secs(5), async move {
            let mut acknowledged = Vec::new();
            while acknowledged.len() < 3 {
                let Some(Ok(WsMessage::Binary(bytes))) = ws.next().await else {
                    break;
                };
                let Ok(frame) = Frame::decode(&bytes) else {
                    continue;
                };
                if frame.kind == Some(FrameType::Ack) {
                    acknowledged.push(frame.message_id);
                }
            }
            acknowledged
        })
        .await
        .expect("presence acknowledgements")
    });

    let mut settings = test_settings();
    settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
    let presence = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (presence_sink, stop_flag) = (Arc::clone(&presence), Arc::clone(&stop));
    let result = client
        .run(
            || stop_flag.load(Ordering::SeqCst),
            |_| panic!("presence frames must not reach the control lane"),
            |_| panic!("presence frames must not reach the live lane"),
            |_| panic!("presence frames must not reach the notice lane"),
            |_| panic!("presence frames must not reach the reply lane"),
            |event| {
                if let WsConnectionEvent::HostPresence { online } = event {
                    let mut presence = presence_sink.lock().expect("presence");
                    presence.push(online);
                    if presence.len() == 2 {
                        stop_flag.store(true, Ordering::SeqCst);
                    }
                }
            },
            None,
        )
        .await;
    assert!(result.is_ok(), "presence frames must not end the session");
    assert_eq!(*presence.lock().expect("presence"), vec![false, true]);
    assert_eq!(server.await.expect("server"), vec![40, 41, 42]);
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn upgrade_host_online_header_emits_presence_before_subscribed() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let _ws = tokio_tungstenite::accept_hdr_async(
            tcp,
            |_request: &Request, mut response: Response| {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                response.headers_mut().insert(
                    HOST_ONLINE_HEADER,
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static("0"),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("ws accept");
        tokio::time::sleep(Duration::from_millis(50)).await;
    });

    let mut settings = test_settings();
    settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "token", Arc::default());
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let (events_sink, stop_flag) = (Arc::clone(&events), Arc::clone(&stop));
    let result = client
        .run(
            || stop_flag.load(Ordering::SeqCst),
            |_| true,
            |_| true,
            |_| true,
            |_| true,
            |event| {
                let mut log = events_sink.lock().expect("events");
                match event {
                    WsConnectionEvent::Connected { .. } => log.push("connected"),
                    WsConnectionEvent::HostPresence { online: false } => {
                        log.push("presence:offline")
                    }
                    WsConnectionEvent::HostPresence { online: true } => log.push("presence:online"),
                    WsConnectionEvent::Subscribed { .. } => {
                        log.push("subscribed");
                        stop_flag.store(true, Ordering::SeqCst);
                    }
                    WsConnectionEvent::Disconnected => log.push("disconnected"),
                }
            },
            None,
        )
        .await;
    assert!(result.is_ok(), "handshake must succeed: {result:?}");
    assert_eq!(
        *events.lock().expect("events"),
        vec!["connected", "presence:offline", "subscribed"],
        "initial presence must arrive before Subscribed so an offline Hub never flashes Connected"
    );
    server.await.expect("server");
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn a_full_session_subscribes_pings_reauths_publishes_and_reconnects() {
    use tokio_tungstenite::tungstenite::handshake::server::{ErrorResponse, Request, Response};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let authorizations = Arc::new(std::sync::Mutex::new(Vec::new()));
    let server_authorizations = Arc::clone(&authorizations);
    let server = tokio::spawn(async move {
        // Connection 1: subscribe, answer a server ping, accept REAUTH and
        // one PUBLISH, then reject the permit with 4401.
        let (stream, _) = listener.accept().await.expect("first accept");
        let auth = Arc::clone(&server_authorizations);
        let mut first = tokio_tungstenite::accept_hdr_async(
            stream,
            move |request: &Request, mut response: Response| {
                let header = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                auth.lock().expect("authorizations").push(header);
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("first handshake");
        first
            .send(WsMessage::Ping(b"server-ping".to_vec().into()))
            .await
            .expect("server ping");
        let mut saw_pong = false;
        let mut saw_reauth = false;
        let mut saw_publish = false;
        while !(saw_pong && saw_reauth && saw_publish) {
            match first.next().await.expect("client frame").expect("socket") {
                WsMessage::Pong(payload) => {
                    assert_eq!(payload.as_ref(), b"server-ping");
                    saw_pong = true;
                }
                WsMessage::Ping(payload) => {
                    first.send(WsMessage::Pong(payload)).await.expect("pong");
                }
                WsMessage::Binary(bytes) => {
                    let frame = Frame::decode(&bytes).expect("decode client frame");
                    match frame.kind {
                        Some(FrameType::Reauth) => {
                            assert_eq!(frame.body, b"permit-1");
                            saw_reauth = true;
                        }
                        Some(FrameType::Publish) => {
                            assert_eq!(frame.correlation, b"req-1");
                            saw_publish = true;
                            let ack = Frame {
                                kind: Some(FrameType::Ack),
                                message_id: frame.message_id,
                                ..Frame::default()
                            };
                            first
                                .send(WsMessage::Binary(ack.encode().unwrap().into()))
                                .await
                                .expect("publish ack");
                        }
                        _ => {}
                    }
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
        first
            .close(Some(CloseFrame {
                code: CloseCode::Library(4401),
                reason: "permit expired".into(),
            }))
            .await
            .expect("permit close");
        drop(first);

        // Connection 2: the renewed permit must be presented, and the
        // connection stays healthy until the client is asked to stop.
        let (stream, _) = listener.accept().await.expect("second accept");
        let auth = Arc::clone(&server_authorizations);
        let mut second = tokio_tungstenite::accept_hdr_async(
            stream,
            move |request: &Request, mut response: Response| {
                let header = request
                    .headers()
                    .get("authorization")
                    .and_then(|value| value.to_str().ok())
                    .unwrap_or_default()
                    .to_owned();
                auth.lock().expect("authorizations").push(header);
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(WS_SUBPROTOCOL),
                );
                Ok::<Response, ErrorResponse>(response)
            },
        )
        .await
        .expect("second handshake");
        second
            .send(WsMessage::Ping(b"server-ping-2".to_vec().into()))
            .await
            .expect("second ping");
        let mut saw_pong = false;
        while !saw_pong {
            match second.next().await.expect("second frame").expect("socket") {
                WsMessage::Pong(payload) => {
                    assert_eq!(payload.as_ref(), b"server-ping-2");
                    saw_pong = true;
                }
                WsMessage::Ping(payload) => {
                    second.send(WsMessage::Pong(payload)).await.expect("pong");
                }
                WsMessage::Close(_) => return,
                _ => {}
            }
        }
        let _ = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(Ok(message)) = second.next().await {
                if matches!(message, WsMessage::Close(_)) {
                    break;
                }
            }
        })
        .await;
    });

    let now = crate::util::now_unix_ms();
    let now_secs = u64::try_from(now).unwrap_or(0) / 1_000;
    let calls = Arc::new(AtomicU64::new(0));
    let calls_for_refresh = Arc::clone(&calls);
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.ping_interval = Duration::from_millis(100);
    settings.reauth_interval = Some(Duration::from_millis(50));
    let client =
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-1", Arc::default())
            .with_permit_refresh(Arc::new(move || {
                let calls = Arc::clone(&calls_for_refresh);
                Box::pin(async move {
                    if calls.fetch_add(1, Ordering::SeqCst) == 0 {
                        PermitRefresh::Fresh {
                            token: "permit-2".to_owned(),
                            expires_at: now_secs + 240,
                        }
                    } else {
                        PermitRefresh::Pending
                    }
                })
            }));

    let publisher_slot = Arc::new(PublisherSlot::default());
    let publisher_for_run = Arc::clone(&publisher_slot);
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = Arc::clone(&stop);
    let stop_for_events = Arc::clone(&stop);
    let events = Arc::new(std::sync::Mutex::new(Vec::new()));
    let events_for_run = Arc::clone(&events);
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                move |event| {
                    let label = match event {
                        WsConnectionEvent::Connected { generation } => {
                            format!("connected:{generation}")
                        }
                        WsConnectionEvent::Subscribed { generation } => {
                            format!("subscribed:{generation}")
                        }
                        WsConnectionEvent::HostPresence { online } => {
                            format!("presence:{online}")
                        }
                        WsConnectionEvent::Disconnected => "disconnected".to_owned(),
                    };
                    if label == "subscribed:2" {
                        stop_for_events.store(true, Ordering::SeqCst);
                    }
                    events_for_run.lock().expect("events").push(label);
                },
                Some(&publisher_for_run),
            )
            .await
    });

    // Wait for the first subscribed generation, then publish through the
    // slot the connection installed.
    tokio::time::timeout(Duration::from_secs(5), async {
        loop {
            let subscribed = events
                .lock()
                .expect("events")
                .iter()
                .any(|event| event == "subscribed:1");
            if subscribed {
                break;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
    })
    .await
    .expect("the first connection must subscribe");
    let request = HostRequest {
        request_id: "req-1".to_owned(),
        host_id: "host".to_owned(),
        device_id: "device".to_owned(),
        kind: whalerein_proto::RequestKind::Query as i32,
        expires_at_unix_ms: now + 30_000,
        body: vec![1, 2, 3],
        ..Default::default()
    };
    let publisher = publisher_slot
        .get()
        .expect("the connection installed a publisher");
    assert!(publisher.publish(&request).await.expect("publish") > 0);

    let outcome = tokio::time::timeout(Duration::from_secs(10), runner)
        .await
        .expect("the connection must reconnect after 4401")
        .expect("runner task");
    assert!(outcome.is_ok(), "a renewable permit is not terminal");
    tokio::time::timeout(Duration::from_secs(5), server)
        .await
        .expect("server")
        .expect("server task");

    let authorizations = authorizations.lock().unwrap();
    assert_eq!(
        *authorizations,
        vec!["Bearer permit-1".to_owned(), "Bearer permit-2".to_owned()],
        "the reconnect must present the renewed permit"
    );
    let events = events.lock().unwrap();
    assert_eq!(
        *events,
        vec![
            "connected:1".to_owned(),
            "subscribed:1".to_owned(),
            "disconnected".to_owned(),
            "connected:2".to_owned(),
            "subscribed:2".to_owned(),
        ]
    );
    assert_eq!(calls.load(Ordering::SeqCst), 1);
}

#[tokio::test]
async fn settings_and_idle_lane_helpers_cover_derived_endpoints_and_fail_closed() {
    let _ = rustls::crypto::aws_lc_rs::default_provider().install_default();
    let http = "http://127.0.0.1:8080/some/path";
    let settings = WsSettings::from_access_url(http).expect("http settings");
    assert_eq!(settings.endpoint.as_str(), "ws://127.0.0.1:8080/v1/ws");
    assert!(!settings.secure());
    assert!(settings.client_config().is_ok());
    assert!(WsSettings::from_access_url("http://access.test:8080/some/path").is_err());
    let secure = WsSettings::from_access_url("https://access.test").expect("https settings");
    assert_eq!(secure.endpoint.as_str(), "wss://access.test/v1/ws");
    assert!(secure.secure());
    assert!(WsSettings::from_access_url("ftp://access.test").is_err());
    assert!(WsSettings::from_access_url("https://user:password@access.test").is_err());

    let client = Arc::new(DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "token",
        Arc::default(),
    ));
    assert!(client.heartbeat_ack_channel().ends_with("/heartbeat-ack"));
    assert!(!client.permit_was_renewed());
    client.replace_token("fresh".to_owned());
    assert!(client.permit_was_renewed());
    client.note_connection_stable();
    assert!(!client.permit_was_renewed());
    assert!(client.request_handle().is_err());

    let request = HostRequest {
        request_id: "request-1".to_owned(),
        host_id: "host".to_owned(),
        ..Default::default()
    };
    let lane = RequestLaneClient::with_fault_reporter(Arc::clone(&client), Arc::new(|_, _| {}));
    assert!(lane.submit(&request).await.is_err());
    assert!(lane.read("request-1").await.is_err());
    assert!(lane.heartbeat("request-1").await.is_err());

    let cloud = DeviceWsClient::with_diagnostics(
        test_settings(),
        "host",
        "device",
        "token",
        Arc::default(),
    )
    .with_cloud_session("session-1".to_owned());
    assert_eq!(cloud.session_id.as_deref(), Some("session-1"));
    assert!(cloud.connection_id.starts_with("session-session-1-"));

    // Unknown or missing discriminators are rejected before any write.
    assert!(Frame::default().encode().is_err());
    let wire = whalerein_proto::WsFrame {
        r#type: 99,
        ..Default::default()
    };
    assert!(Frame::decode(&wire.encode_to_vec()).is_err());
    let oversized = Frame {
        kind: Some(FrameType::Publish),
        channel: "x".repeat(u16::MAX as usize + 1),
        ..Frame::default()
    };
    assert!(oversized.encode().is_err());
}

#[tokio::test]
#[allow(clippy::result_large_err)]
async fn handshake_401_refreshes_managed_permit_and_reconnects() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        // First handshake arrives with the expired permit: refuse with 401.
        let (first, _) = listener.accept().await.expect("accept 1");
        let mut rejected = false;
        let _ = tokio_tungstenite::accept_hdr_async(
            first,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
             resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                let auth = req
                    .headers()
                    .get("authorization")
                    .and_then(|v| v.to_str().ok());
                if auth == Some("Bearer expired-permit") {
                    rejected = true;
                    let err = tokio_tungstenite::tungstenite::http::Response::builder()
                        .status(401)
                        .body(Some("permit expired".to_owned()))
                        .unwrap();
                    return Err(err);
                }
                Ok(resp)
            },
        )
        .await;
        assert!(rejected, "first handshake must use expired-permit");

        // Second handshake arrives with the renewed permit: accept and echo subprotocol.
        let (second, _) = listener.accept().await.expect("accept 2");
        let stream = tokio_tungstenite::accept_hdr_async(
            second,
            |req: &tokio_tungstenite::tungstenite::handshake::server::Request,
             mut resp: tokio_tungstenite::tungstenite::handshake::server::Response| {
                assert_eq!(
                    req.headers()
                        .get("authorization")
                        .and_then(|v| v.to_str().ok()),
                    Some("Bearer fresh-permit")
                );
                resp.headers_mut()
                    .insert("sec-websocket-protocol", WS_SUBPROTOCOL.parse().unwrap());
                Ok(resp)
            },
        )
        .await
        .expect("accept 2 handshake");
        let (_tx, mut rx) = stream.split();
        let _ = rx.next().await;
    });

    let mut settings = test_settings();
    settings.endpoint = Url::parse(&format!("ws://{addr}/v1/ws")).expect("url");
    let calls = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let calls_for_refresh = Arc::clone(&calls);
    let client = DeviceWsClient::with_diagnostics(
        settings,
        "host",
        "device",
        "expired-permit",
        Arc::default(),
    )
    .with_permit_refresh(Arc::new(move || {
        let calls = Arc::clone(&calls_for_refresh);
        Box::pin(async move {
            calls.fetch_add(1, Ordering::SeqCst);
            PermitRefresh::Fresh {
                token: "fresh-permit".to_owned(),
                expires_at: std::time::SystemTime::now()
                    .duration_since(std::time::UNIX_EPOCH)
                    .expect("clock")
                    .as_millis() as u64
                    + 300_000,
            }
        })
    }));

    let subscribed = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let subscribed_check = Arc::clone(&subscribed);
    let result = client
        .run(
            || subscribed_check.load(Ordering::SeqCst),
            |_| true,
            |_| true,
            |_| true,
            |_| true,
            |event| {
                if matches!(event, WsConnectionEvent::Subscribed { .. }) {
                    subscribed.store(true, Ordering::SeqCst);
                }
            },
            None,
        )
        .await;
    assert!(
        result.is_ok(),
        "401 with managed refresh must recover: {result:?}"
    );
    assert!(subscribed.load(Ordering::SeqCst));
    assert_eq!(calls.load(Ordering::SeqCst), 1);
    server.await.expect("server task");
}

use crate::CoreError;

const QUOTA_REASON: u32 = whalerein_proto::ErrorCode::QuotaExhausted as u32;

#[test]
fn frame_round_trips_the_reason_and_retry_hint() {
    let frame = Frame {
        kind: Some(FrameType::Deliver),
        error_code: 503,
        reason: QUOTA_REASON,
        retry_after_ms: 90_000,
        channel: "host/h/device/d/state".to_owned(),
        ..Frame::default()
    };
    let decoded = Frame::decode(&frame.encode().expect("encode")).expect("decode");
    assert_eq!(decoded, frame);
    let plain = Frame {
        kind: Some(FrameType::Deliver),
        ..Frame::default()
    };
    let decoded = Frame::decode(&plain.encode().expect("encode")).expect("decode");
    assert_eq!((decoded.reason, decoded.retry_after_ms), (0, 0));
}

/// A quota-blocked lane reply is retryable by status but must never be
/// retried as a transport failure: it names the quota and its retry hint.
#[test]
fn a_quota_status_becomes_a_typed_quota_error_with_the_retry_hint() {
    let reply = status_reply_with(503, QUOTA_REASON, 1_500).expect("status reply");
    let RequestLaneReply::Failure {
        terminal,
        status,
        detail,
        hint,
    } = reply
    else {
        panic!("a status reply is a failure");
    };
    assert!(!terminal, "quota stays retryable after the reset");
    let error = reply_failure(terminal, status, detail, hint);
    assert!(error.quota_exhausted());
    assert!(!error.is_retryable_transport(), "{error:?}");
    assert_eq!(error.status, Some(503));
    assert_eq!(error.retry_after_ms, Some(1_500));
    assert!(matches!(
        CoreError::from(error),
        CoreError::QuotaExhausted {
            retry_after_ms: Some(1_500),
            ..
        }
    ));
    // An unknown reset keeps the typed error without a hint.
    let unknown = reply_failure(
        false,
        Some(503),
        "d",
        LaneHint {
            reason: QUOTA_REASON,
            retry_after_ms: 0,
        },
    );
    assert!(unknown.quota_exhausted());
    assert_eq!(unknown.retry_after_ms, None);
}

/// A plain 503, a reason on a non-503 status, and lost authority never turn
/// into a quota error. Only 403 is authority lost.
#[test]
fn only_a_503_with_the_quota_reason_is_a_quota_error() {
    let plain = reply_failure(false, Some(503), "d", LaneHint::default());
    assert!(plain.is_retryable_transport());
    assert!(!plain.quota_exhausted());
    for status in [403u16, 404, 409] {
        let error = reply_failure(
            true,
            Some(status),
            "d",
            LaneHint {
                reason: QUOTA_REASON,
                retry_after_ms: 5,
            },
        );
        assert!(!error.quota_exhausted(), "status {status}");
        assert_eq!(error.retry_after_ms, None, "status {status}");
    }
    let lost = CoreError::from(reply_failure(true, Some(403), "d", LaneHint::default()));
    assert!(lost.device_authorization_lost());
    let quota = CoreError::from(reply_failure(
        false,
        Some(503),
        "d",
        LaneHint {
            reason: QUOTA_REASON,
            retry_after_ms: 1,
        },
    ));
    assert!(!quota.device_authorization_lost());
    let outage = CoreError::from(plain);
    assert!(!outage.device_authorization_lost());
}

#[tokio::test]
async fn quota_statuses_reach_every_lane_call_as_quota_errors() {
    for lane in [
        RequestLane::Receipt,
        RequestLane::State,
        RequestLane::HeartbeatAck,
    ] {
        let (client, mut outbound) = request_client();
        let requests = client.requests.clone();
        tokio::spawn(async move {
            let _ = outbound.recv().await.expect("lane frame");
            let failure = status_reply_with(503, QUOTA_REASON, 2_000).expect("quota status");
            requests.dispatch(3, lane, "req-1", failure);
        });
        let error = match lane {
            RequestLane::Receipt => client
                .submit_request_ws(&command_request("req-1"))
                .await
                .map(|_| ()),
            RequestLane::State => client.read_request_ws("req-1").await.map(|_| ()),
            RequestLane::HeartbeatAck => client.heartbeat_request_ws("req-1").await,
        }
        .expect_err("a quota status fails the call");
        assert!(error.quota_exhausted(), "{lane:?}: {error:?}");
        assert_eq!(error.retry_after_ms, Some(2_000), "{lane:?}");
        assert!(!error.is_retryable_transport(), "{lane:?}");
    }
}

#[tokio::test]
async fn a_deliver_frame_with_a_quota_reason_dispatches_the_hint() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let server = tokio::spawn(async move {
        let (tcp, _) = listener.accept().await.expect("accept");
        let _ws = tokio_tungstenite::accept_async(tcp)
            .await
            .expect("ws accept");
        tokio::time::sleep(Duration::from_secs(1)).await;
    });
    let (ws_stream, _) = tokio_tungstenite::connect_async(format!("ws://{addr}"))
        .await
        .expect("connect");
    let (mut sink, _stream) = ws_stream.split();
    let (client, _outbound) = request_client();
    for (lane, channel) in [
        (RequestLane::Receipt, client.receipt_channel()),
        (RequestLane::State, client.state_channel()),
        (RequestLane::HeartbeatAck, client.heartbeat_ack_channel()),
    ] {
        let (guard, mut waiter) = client
            .requests
            .register(3, "req-q", lane)
            .expect("register waiter");
        let frame = Frame {
            kind: Some(FrameType::Deliver),
            flags: FLAG_RELIABLE,
            message_id: 7,
            error_code: 503,
            reason: QUOTA_REASON,
            retry_after_ms: 4_000,
            channel,
            correlation: b"req-q".to_vec(),
            ..Frame::default()
        };
        let outcome = client
            .handle_frame(
                frame,
                3,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut |_| true,
                &mut sink,
            )
            .await;
        assert!(matches!(outcome, FrameOutcome::Continue));
        match waiter.try_recv() {
            Ok(Ok(RequestLaneReply::Failure { terminal, hint, .. })) => {
                assert!(!terminal, "{lane:?}");
                assert_eq!(hint.reason, QUOTA_REASON, "{lane:?}");
                assert_eq!(hint.retry_after_ms, 4_000, "{lane:?}");
            }
            other => panic!("expected a quota failure on {lane:?}, got {other:?}"),
        }
        drop(guard);
    }
    server.abort();
}

#[test]
fn happy_eyeballs_interleaves_families_preferring_the_resolver_order() {
    use std::net::{IpAddr, Ipv4Addr, Ipv6Addr, SocketAddr};

    let v6_a = SocketAddr::new(IpAddr::V6(Ipv6Addr::LOCALHOST), 443);
    let v6_b = SocketAddr::new(IpAddr::V6(Ipv6Addr::UNSPECIFIED), 443);
    let v4_a = SocketAddr::new(IpAddr::V4(Ipv4Addr::LOCALHOST), 443);
    let v4_b = SocketAddr::new(IpAddr::V4(Ipv4Addr::UNSPECIFIED), 443);

    assert_eq!(
        happy_eyeballs_addresses(vec![v6_a, v6_b, v4_a, v4_b]),
        vec![v6_a, v4_a, v6_b, v4_b],
        "an IPv6-first resolver answer must alternate IPv6 and IPv4"
    );
    assert_eq!(
        happy_eyeballs_addresses(vec![v4_a, v4_b, v6_a, v6_b]),
        vec![v4_a, v6_a, v4_b, v6_b],
        "an IPv4-first resolver answer must stay IPv4-first"
    );
}

#[tokio::test]
async fn happy_eyeballs_staggers_past_a_black_holed_first_address() {
    use std::net::SocketAddr;

    let black_hole: SocketAddr = "203.0.113.7:9".parse().unwrap();
    let healthy: SocketAddr = "198.51.100.7:9".parse().unwrap();
    let started = tokio::time::Instant::now();
    let picked = race_connects(
        vec![black_hole, healthy],
        Duration::from_millis(250),
        move |address| async move {
            if address == black_hole {
                std::future::pending::<std::io::Result<SocketAddr>>().await
            } else {
                Ok(address)
            }
        },
    )
    .await
    .expect("the second address must win when the first never answers");
    assert_eq!(picked, healthy);
    assert!(
        started.elapsed() >= Duration::from_millis(200),
        "the second attempt must be staggered, not started in the same tick"
    );
    assert!(
        started.elapsed() < Duration::from_secs(2),
        "a black-holed family must not delay the healthy family beyond the stagger"
    );
}

#[test]
fn connectivity_probe_uses_a_tight_1500ms_budget() {
    assert_eq!(CONNECTIVITY_PROBE_TIMEOUT, Duration::from_millis(1_500));
}

#[tokio::test(start_paused = true)]
async fn bug55_reauth_cadence_rearms_after_permit_renewal() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let reauth_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reauth_count_for_server = Arc::clone(&reauth_count);
    let renewed = Arc::new(tokio::sync::Notify::new());
    let renewed_for_server = Arc::clone(&renewed);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        #[allow(clippy::result_large_err)]
        let callback = |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                        mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if let Some(protocol) = request.headers().get("sec-websocket-protocol") {
                if let Some(selected) = protocol
                    .to_str()
                    .ok()
                    .and_then(|value| value.split(',').map(str::trim).find(|p| *p == WS_SUBPROTOCOL))
                {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        selected.parse().expect("header"),
                    );
                }
            }
            Ok(response)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
            .await
            .expect("ws accept");
        while let Some(Ok(message)) = ws.next().await {
            match message {
                WsMessage::Binary(bytes) => {
                    let frame = Frame::decode(&bytes).expect("decode client frame");
                    match frame.kind {
                        Some(FrameType::Subscribe) => {
                            let ack = Frame {
                                kind: Some(FrameType::Ack),
                                message_id: frame.message_id,
                                ..Default::default()
                            };
                            let _ = ws
                                .send(WsMessage::Binary(ack.encode().expect("encode").into()))
                                .await;
                        }
                        Some(FrameType::Reauth) => {
                            reauth_count_for_server.fetch_add(1, Ordering::SeqCst);
                            let ack = Frame {
                                kind: Some(FrameType::Ack),
                                message_id: frame.message_id,
                                ..Default::default()
                            };
                            let _ = ws
                                .send(WsMessage::Binary(ack.encode().expect("encode").into()))
                                .await;
                            if frame.body == b"permit-2" {
                                renewed_for_server.notify_one();
                            }
                        }
                        _ => {}
                    }
                }
                WsMessage::Ping(payload) => {
                    let _ = ws.send(WsMessage::Pong(payload)).await;
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    let now = crate::util::now_unix_ms() as u64 / 1_000;
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.reauth_interval = Some(Duration::from_secs(120));
    settings.ping_interval = Duration::from_secs(60);
    let client = Arc::new(
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-1", Arc::default())
            .with_permit_expiry(now + 2)
            .with_permit_refresh(Arc::new(move || {
                Box::pin(async move {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: now + 300,
                    }
                })
            })),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = Arc::clone(&stop);
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| (),
                None,
            )
            .await
    });

    // Wait for the initial renewal to complete (advancing virtual time so the 1s
    // renewal timer fires while TCP I/O progresses).
    let mut saw_renewal = false;
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        if reauth_count.load(Ordering::SeqCst) > 0 {
            saw_renewal = true;
            break;
        }
    }
    assert!(
        saw_renewal,
        "expected initial permit renewal to send Reauth"
    );

    // Advance virtual time 30s after renewal. With renewed expires_at = now + 300
    // and reauth_interval = 120s, the reauth timer must be re-armed to 120s instead
    // of remaining stuck at the initial 1s near-expiry cadence.
    for _ in 0..30 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }
    let total_reauths = reauth_count.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    server.abort();

    assert!(
        total_reauths <= 2,
        "reauth cadence stayed locked to near-expiry 1s interval after renewal: received {total_reauths} Reauth frames in 30s"
    );
}

#[tokio::test(start_paused = true)]
async fn bug55_unchanged_permit_refresh_does_not_starve_periodic_reauth() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let reauth_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reauth_count_for_server = Arc::clone(&reauth_count);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        #[allow(clippy::result_large_err)]
        let callback = |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                        mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if let Some(protocol) = request.headers().get("sec-websocket-protocol") {
                if let Some(selected) = protocol
                    .to_str()
                    .ok()
                    .and_then(|value| value.split(',').map(str::trim).find(|p| *p == WS_SUBPROTOCOL))
                {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        selected.parse().expect("header"),
                    );
                }
            }
            Ok(response)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
            .await
            .expect("ws accept");
        while let Some(Ok(message)) = ws.next().await {
            match message {
                WsMessage::Binary(bytes) => {
                    let frame = Frame::decode(&bytes).expect("decode client frame");
                    match frame.kind {
                        Some(FrameType::Subscribe) | Some(FrameType::Reauth) => {
                            if frame.kind == Some(FrameType::Reauth) {
                                reauth_count_for_server.fetch_add(1, Ordering::SeqCst);
                            }
                            let ack = Frame {
                                kind: Some(FrameType::Ack),
                                message_id: frame.message_id,
                                ..Default::default()
                            };
                            let _ = ws
                                .send(WsMessage::Binary(ack.encode().expect("encode").into()))
                                .await;
                        }
                        _ => {}
                    }
                }
                WsMessage::Ping(payload) => {
                    let _ = ws.send(WsMessage::Pong(payload)).await;
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    // Use fixed_expiry = now + 45: reauth_interval = min(25s, 22s) = 22s;
    // renew_delay = 30s -> first reauth at 22s, renew at 30s, then every 10s
    // (PERMIT_RENEW_RETRY at 40s, 50s, 60s, 70s). Between t=30s and t=75s,
    // periodic REAUTH (every 22s) must still fire at t=44s and t=66s instead
    // of being starved by the 10s unchanged-permit refresh loop.
    let now = crate::util::now_unix_ms() as u64 / 1_000;
    let fixed_expiry = now + 45;
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.reauth_interval = Some(Duration::from_secs(25));
    settings.ping_interval = Duration::from_secs(60);
    let client = Arc::new(
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-same", Arc::default())
            .with_permit_expiry(fixed_expiry)
            .with_permit_refresh(Arc::new(move || {
                Box::pin(async move {
                    PermitRefresh::Fresh {
                        token: "permit-same".to_owned(),
                        expires_at: fixed_expiry,
                    }
                })
            })),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = Arc::clone(&stop);
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| (),
                None,
            )
            .await
    });

    // Advance 75s in 1s increments so both renewal retries (at 30, 40, 50, 60, 70s)
    // and periodic REAUTH (at 22, 44, 66s) get a chance to fire.
    for _ in 0..75 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }
    let total_reauths = reauth_count.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    server.abort();

    assert!(
        total_reauths >= 3,
        "unchanged PermitRefresh::Fresh starved periodic REAUTH: expected >= 3 Reauth frames in 75s, got {total_reauths}"
    );
}

#[test]
fn bug55_reauth_interval_clamps_to_half_ttl_and_respects_bounds() {
    assert_eq!(reauth_interval(None, Some(1_000), 900), None);
    assert_eq!(
        reauth_interval(Some(Duration::from_secs(120)), None, 900),
        Some(Duration::from_secs(120))
    );
    // Already expired or 0-2s remaining clamps to minimum 1s.
    assert_eq!(
        reauth_interval(Some(Duration::from_secs(120)), Some(900), 900),
        Some(Duration::from_secs(1))
    );
    assert_eq!(
        reauth_interval(Some(Duration::from_secs(120)), Some(902), 900),
        Some(Duration::from_secs(1))
    );
    // 60s remaining -> half TTL = 30s < 120s configured.
    assert_eq!(
        reauth_interval(Some(Duration::from_secs(120)), Some(960), 900),
        Some(Duration::from_secs(30))
    );
    // 300s remaining -> half TTL = 150s > 120s configured -> configured 120s wins.
    assert_eq!(
        reauth_interval(Some(Duration::from_secs(120)), Some(1_200), 900),
        Some(Duration::from_secs(120))
    );
}

#[tokio::test(start_paused = true)]
async fn final_rev_permit_refresh_with_zero_expires_at_does_not_lock_reauth_to_1s_loop() {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0")
        .await
        .expect("bind");
    let addr = listener.local_addr().expect("addr");
    let reauth_count = Arc::new(std::sync::atomic::AtomicUsize::new(0));
    let reauth_count_for_server = Arc::clone(&reauth_count);

    let server = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("accept");
        #[allow(clippy::result_large_err)]
        let callback = |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                        mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if let Some(protocol) = request.headers().get("sec-websocket-protocol") {
                if let Some(selected) = protocol
                    .to_str()
                    .ok()
                    .and_then(|value| value.split(',').map(str::trim).find(|p| *p == WS_SUBPROTOCOL))
                {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        selected.parse().expect("header"),
                    );
                }
            }
            Ok(response)
        };
        let mut ws = tokio_tungstenite::accept_hdr_async(stream, callback)
            .await
            .expect("ws accept");
        while let Some(Ok(message)) = ws.next().await {
            match message {
                WsMessage::Binary(bytes) => {
                    let frame = Frame::decode(&bytes).expect("decode client frame");
                    match frame.kind {
                        Some(FrameType::Subscribe) | Some(FrameType::Reauth) => {
                            if frame.kind == Some(FrameType::Reauth) {
                                reauth_count_for_server.fetch_add(1, Ordering::SeqCst);
                            }
                            let ack = Frame {
                                kind: Some(FrameType::Ack),
                                message_id: frame.message_id,
                                ..Default::default()
                            };
                            let _ = ws
                                .send(WsMessage::Binary(ack.encode().expect("encode").into()))
                                .await;
                        }
                        _ => {}
                    }
                }
                WsMessage::Ping(payload) => {
                    let _ = ws.send(WsMessage::Pong(payload)).await;
                }
                WsMessage::Close(_) => break,
                _ => {}
            }
        }
    });

    let now = crate::util::now_unix_ms() as u64 / 1_000;
    let mut settings = WsSettings::parse(&format!("ws://{addr}/v1/ws")).expect("settings");
    settings.reauth_interval = Some(Duration::from_secs(120));
    settings.ping_interval = Duration::from_secs(60);
    // Initial permit expires in 2s; renewal returns a new token with expires_at = 0
    // (unknown expiry). self.permit_expiry() normalizes 0 -> None, so reauth_interval
    // must use configured 120s instead of clamping Some(0) to a 1s REAUTH storm.
    let client = Arc::new(
        DeviceWsClient::with_diagnostics(settings, "host", "device", "permit-1", Arc::default())
            .with_permit_expiry(now + 2)
            .with_permit_refresh(Arc::new(move || {
                Box::pin(async move {
                    PermitRefresh::Fresh {
                        token: "permit-2".to_owned(),
                        expires_at: 0,
                    }
                })
            })),
    );
    let stop = Arc::new(std::sync::atomic::AtomicBool::new(false));
    let stop_for_run = Arc::clone(&stop);
    let runner = tokio::spawn(async move {
        client
            .run(
                || stop_for_run.load(Ordering::SeqCst),
                |_| true,
                |_| true,
                |_| true,
                |_| true,
                |_| (),
                None,
            )
            .await
    });

    let mut saw_renewal = false;
    for _ in 0..5 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
        if reauth_count.load(Ordering::SeqCst) > 0 {
            saw_renewal = true;
            break;
        }
    }
    assert!(
        saw_renewal,
        "expected initial permit renewal to send Reauth"
    );

    for _ in 0..30 {
        tokio::time::advance(Duration::from_secs(1)).await;
        for _ in 0..16 {
            tokio::task::yield_now().await;
        }
    }
    let total_reauths = reauth_count.load(Ordering::SeqCst);
    stop.store(true, Ordering::SeqCst);
    let _ = tokio::time::timeout(Duration::from_secs(5), runner).await;
    server.abort();

    assert!(
        total_reauths <= 2,
        "PermitRefresh::Fresh with expires_at=0 locked REAUTH to a 1s loop: received {total_reauths} Reauth frames in 30s"
    );
}
