//! Real `ws::run` disconnect/reconnect with the background session-alert monitor.
//!
//! The host connects to an in-process relay, publishes an attention alert on the
//! `svc/alerts` lane, loses the socket, reconnects, and must go back to a fresh
//! silent baseline with new alerts reaching the replacement connection.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::sync::{mpsc, oneshot, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::synthetic::{session, SyntheticAdapter, SyntheticInstanceSpec};
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::{HostRouter, SessionAlertConfig};
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{
    util::now_unix_ms, ApprovalRequest, AuthorityId, Hub, HubConfig, ServiceMode, SourceEvent,
    StoreKind,
};
use whalerein_proto::{HostResult, SessionAlertSignal};

const TYPE_SUBSCRIBE: u8 = 1;
const TYPE_PUBLISH: u8 = 3;
const TYPE_ACK: u8 = 5;
const REGISTRATION: &str = "reg-ws-alerts";
const HOST_ID: &str = "host-1";

#[derive(Debug)]
enum RelayEvent {
    Ready {
        connection: usize,
    },
    Alert {
        connection: usize,
        signal: SessionAlertSignal,
    },
}

async fn serve_connection(
    stream: tokio::net::TcpStream,
    connection: usize,
    events: mpsc::UnboundedSender<RelayEvent>,
    mut close: oneshot::Receiver<()>,
) {
    #[allow(clippy::result_large_err)]
    let mut socket = tokio_tungstenite::accept_hdr_async(
        stream,
        |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
         mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
            if request
                .headers()
                .get("sec-websocket-protocol")
                .is_some_and(|value| value == ws::SUBPROTOCOL)
            {
                response.headers_mut().insert(
                    "sec-websocket-protocol",
                    tokio_tungstenite::tungstenite::http::HeaderValue::from_static(ws::SUBPROTOCOL),
                );
            }
            Ok(response)
        },
    )
    .await
    .expect("websocket upgrade");
    let mut ready_sent = false;
    loop {
        tokio::select! {
            _ = &mut close => return,
            message = socket.next() => {
                let Some(Ok(Message::Binary(bytes))) = message else { return };
                let Ok(frame) = Frame::decode(bytes.as_ref()) else { return };
                match frame.kind {
                    TYPE_SUBSCRIBE => {
                        let ack = Frame {
                            kind: TYPE_ACK,
                            message_id: frame.message_id,
                            correlation: frame.channel.clone(),
                            ..Frame::new(TYPE_ACK, frame.channel.clone())
                        };
                        socket
                            .send(Message::Binary(ack.encode().unwrap().into()))
                            .await
                            .unwrap();
                    }
                    TYPE_PUBLISH => {
                        let ack = Frame {
                            kind: TYPE_ACK,
                            message_id: frame.message_id,
                            correlation: frame.channel.clone(),
                            ..Frame::new(TYPE_ACK, frame.channel.clone())
                        };
                        socket
                            .send(Message::Binary(ack.encode().unwrap().into()))
                            .await
                            .unwrap();
                        if frame.channel == format!("host/{HOST_ID}/svc/alerts") {
                            if let Ok(signal) = SessionAlertSignal::decode(frame.body.as_slice()) {
                                let _ = events.send(RelayEvent::Alert { connection, signal });
                            }
                        } else if !ready_sent
                            && frame.channel == format!("host/{HOST_ID}/result")
                            && HostResult::decode(frame.body.as_slice())
                                .is_ok_and(|result| result.request_id.is_empty())
                        {
                            ready_sent = true;
                            let _ = events.send(RelayEvent::Ready { connection });
                        }
                    }
                    _ => {}
                }
            }
        }
    }
}

async fn wait_for_ready(events: &mut mpsc::UnboundedReceiver<RelayEvent>, connection: usize) {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(RelayEvent::Ready {
                connection: ready_connection,
            }) = events.recv().await
            {
                if ready_connection == connection {
                    return;
                }
            }
        }
    })
    .await
    .unwrap_or_else(|_| panic!("connection {connection} did not publish HostReady"));
}

async fn wait_for_alert(
    events: &mut mpsc::UnboundedReceiver<RelayEvent>,
    connection: usize,
    phase: i32,
    pending_count: u32,
) -> SessionAlertSignal {
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Some(RelayEvent::Alert {
                connection: alert_connection,
                signal,
            }) = events.recv().await
            {
                if alert_connection == connection {
                    assert_eq!(signal.phase, phase, "unexpected alert phase");
                    assert_eq!(
                        signal.pending_count, pending_count,
                        "unexpected pending count"
                    );
                    return signal;
                }
            }
        }
    })
    .await
    .expect("session alert was not published over the websocket")
}

/// Count live adapter watches without changing the detector's phase: the
/// detector ignores `SessionUpserted`, and `emit` prunes closed watch senders.
fn live_watchers(adapter: &SyntheticAdapter) -> usize {
    adapter.emit(
        REGISTRATION,
        SourceEvent::SessionUpserted(session("native-1", "Session one", true, true, None)),
    )
}

async fn wait_for_live_watchers(adapter: &SyntheticAdapter, expected: usize) {
    for _ in 0..600 {
        if live_watchers(adapter) == expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!(
        "expected {expected} live adapter watch(es), found {}",
        live_watchers(adapter)
    );
}

async fn wait_for_state_reads(adapter: &SyntheticAdapter, expected: usize) {
    for _ in 0..600 {
        if adapter.state_reads(REGISTRATION) >= expected {
            return;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }
    panic!("detector baseline did not sample the run phase {expected} time(s)");
}

#[tokio::test]
async fn real_ws_reconnect_releases_the_alert_watch_and_rebaselines() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let spec = SyntheticInstanceSpec::new(
        REGISTRATION,
        REGISTRATION,
        REGISTRATION,
        StoreKind::Isolated,
    )
    .with_session(session("native-1", "Session one", true, true, None))
    .with_runtime_phase("running");
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate(REGISTRATION).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        HOST_ID,
        HostIdentity::generate(),
    ));
    router.enable_session_alerts_with(SessionAlertConfig {
        tick: Duration::from_millis(20),
        running_throttle: Duration::from_millis(50),
        query_timeout: Duration::from_millis(500),
        ..Default::default()
    });

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (events_tx, mut events) = mpsc::unbounded_channel::<RelayEvent>();
    let (close_first_tx, close_first_rx) = oneshot::channel::<()>();
    let relay = tokio::spawn(async move {
        let (first, _) = listener.accept().await.expect("accept first connection");
        serve_connection(first, 1, events_tx.clone(), close_first_rx).await;
        let (second, _) = listener.accept().await.expect("accept second connection");
        // Keep this sender alive so the second connection only ends when the
        // task is aborted by the test teardown.
        let (_keep_second_open, keep_second_open_rx) = oneshot::channel::<()>();
        serve_connection(second, 2, events_tx, keep_second_open_rx).await;
    });

    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = WsConfig {
        host: "127.0.0.1".into(),
        port,
        path: String::new(),
        username: format!("host:{HOST_ID}"),
        password: "fixture".into(),
        tls: None,
    };
    let mut task = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));

    wait_for_ready(&mut events, 1).await;
    // The monitor opens its Host-owned watch and installs the running baseline.
    wait_for_live_watchers(&adapter, 1).await;
    wait_for_state_reads(&adapter, 1).await;

    let approval = ApprovalRequest {
        native_id: "approval-ws".into(),
        session: whalerein_hub::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "needs access".into(),
        version: 1,
        expires_at_unix_ms: now_unix_ms() + 60_000,
        native_guard: "guard-ws".into(),
    };
    assert!(adapter.set_approvals(REGISTRATION, vec![approval.clone()]));
    adapter.emit(
        REGISTRATION,
        SourceEvent::ApprovalRequested(approval.clone()),
    );
    let first = wait_for_alert(&mut events, 1, 2, 1).await;
    assert_eq!(first.host_id, HOST_ID);

    // Drop the relay socket. `ws::run` detects the EOF, detaches the outbox,
    // and the monitor releases its adapter watch instead of consuming
    // transitions it cannot forward.
    close_first_tx.send(()).unwrap();
    wait_for_live_watchers(&adapter, 0).await;

    // The replacement connection installs a new outbox. The monitor re-opens
    // its watch and installs a fresh silent baseline (attention was already
    // pending before the gap, so no new alert is raised for it).
    wait_for_ready(&mut events, 2).await;
    wait_for_live_watchers(&adapter, 1).await;
    wait_for_state_reads(&adapter, 2).await;
    tokio::time::timeout(Duration::from_millis(120), async {
        loop {
            match events.recv().await {
                Some(RelayEvent::Alert {
                    connection: 2,
                    signal,
                }) => {
                    panic!("reconnect baseline must be silent, got {signal:?}")
                }
                Some(_) => continue,
                None => return,
            }
        }
    })
    .await
    .unwrap_or(());

    // Resolving the approval on the desktop with the turn still running must
    // publish the withdrawal on the replacement connection.
    assert!(adapter.set_approvals(REGISTRATION, Vec::new()));
    adapter.emit(
        REGISTRATION,
        SourceEvent::ApprovalResolved {
            native_id: approval.native_id,
        },
    );
    let withdrawn = wait_for_alert(&mut events, 2, 1, 0).await;
    assert_eq!(withdrawn.host_id, HOST_ID);
    assert_eq!(
        withdrawn.route_key, first.route_key,
        "the route key is stable across the reconnect"
    );
    assert_ne!(withdrawn.event_id, first.event_id);

    shutdown.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), &mut task).await;
    relay.abort();
}
