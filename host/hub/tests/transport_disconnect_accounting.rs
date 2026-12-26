//! A live Host connection that ends must be recorded as a disconnect.
//!
//! Access and other relays can close a WebSocket cleanly (normal close, server
//! restart) or the TCP stream can end without a close frame. Both are connection
//! losses: the Host must record them in the disconnect history and degrade the
//! link so urgent idle route checks can react to a flapping connection.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::protocol::frame::coding::CloseCode;
use tokio_tungstenite::tungstenite::protocol::CloseFrame;
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::runtime::CloudState;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

const TYPE_PUBLISH: u8 = 3;

#[tokio::test]
async fn one_failed_connect_records_exactly_one_disconnect() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").expect("authority"),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        "host-1",
        HostIdentity::generate(),
    ));
    // A port with no listener makes the first connect fail immediately.
    let port = {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        listener.local_addr().unwrap().port()
    };
    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = WsConfig {
        host: "127.0.0.1".into(),
        port,
        path: String::new(),
        username: "host:host-1".into(),
        password: "fixture".into(),
        tls: None,
    };
    let runner = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));
    let deadline = tokio::time::Instant::now() + Duration::from_secs(10);
    while router.recent_disconnect_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a failed connect must record a disconnect"
        );
        tokio::time::sleep(Duration::from_millis(2)).await;
    }
    assert_eq!(
        router.recent_disconnect_count(),
        1,
        "one failed connect attempt must be recorded exactly once"
    );
    let _ = shutdown.send(true);
    runner.abort();
}

#[tokio::test]
async fn a_clean_relay_close_records_a_disconnect_and_degrades_the_link() {
    assert_relay_loss_records_disconnect(RelayLoss::Close(Some(CloseFrame {
        code: CloseCode::Normal,
        reason: "relay restart".into(),
    })))
    .await;
}

#[tokio::test]
async fn a_relay_stream_end_without_a_close_frame_records_a_disconnect() {
    assert_relay_loss_records_disconnect(RelayLoss::Close(None)).await;
}

#[tokio::test]
async fn a_malformed_relay_frame_records_a_disconnect_and_degrades_the_link() {
    assert_relay_loss_records_disconnect(RelayLoss::MalformedFrame).await;
}

enum RelayLoss {
    Close(Option<CloseFrame>),
    MalformedFrame,
}

async fn assert_relay_loss_records_disconnect(loss: RelayLoss) {
    let malformed = matches!(&loss, RelayLoss::MalformedFrame);
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").expect("authority"),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        "host-1",
        HostIdentity::generate(),
    ));
    let diagnostics = Arc::new(Diagnostics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (closed_tx, mut closed_rx) = mpsc::channel::<()>(1);
    let (release_tx, mut release_rx) = mpsc::channel::<()>(1);
    let (reconnected_tx, mut reconnected_rx) = mpsc::channel::<()>(1);

    let relay = tokio::spawn(async move {
        let (stream, _request) = listener.accept().await.expect("first accept");
        let mut socket = accept(stream).await;
        // Wait for a live Host publish (HostReady) before dropping the relay
        // side, so the test cannot mistake a pre-ready connect failure for the
        // loss of an established connection.
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    let frame = Frame::decode(bytes.as_ref()).expect("client frame");
                    if frame.kind == TYPE_PUBLISH {
                        break;
                    }
                }
                Some(Ok(_)) => {}
                _ => break,
            }
        }
        if malformed {
            // Keep the first socket open: the malformed frame alone must be
            // accounted for as the loss, before any EOF/close could do so.
            let _ = socket.send(Message::Binary(vec![0u8; 10].into())).await;
            let _ = socket.flush().await;
            closed_tx.send(()).await.unwrap();
            let _ = release_rx.recv().await;
            let (stream, _request) = listener.accept().await.expect("second accept");
            let mut second = accept(stream).await;
            reconnected_tx.send(()).await.unwrap();
            let _ = tokio::time::timeout(Duration::from_secs(5), second.next()).await;
            drop(socket);
            return;
        }
        let close = match loss {
            RelayLoss::Close(close) => close,
            RelayLoss::MalformedFrame => unreachable!("handled above"),
        };
        if let Some(frame) = close {
            let _ = socket.send(Message::Close(Some(frame))).await;
            let _ = socket.flush().await;
            drop(socket);
        } else {
            // Drop the TCP stream without a WebSocket close frame.
            drop(socket);
        }
        closed_tx.send(()).await.unwrap();

        // Keep the listener from accepting the replacement until the test has
        // observed the outage bookkeeping.
        let _ = release_rx.recv().await;
        let (stream, _request) = listener.accept().await.expect("second accept");
        let mut socket = accept(stream).await;
        reconnected_tx.send(()).await.unwrap();
        let _ = tokio::time::timeout(Duration::from_secs(5), socket.next()).await;
    });

    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = WsConfig {
        host: "127.0.0.1".into(),
        port,
        path: String::new(),
        username: "host:host-1".into(),
        password: "fixture".into(),
        tls: None,
    };
    let runner = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));

    tokio::time::timeout(Duration::from_secs(10), closed_rx.recv())
        .await
        .expect("the relay must close the first connection")
        .expect("closed signal");
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while router.recent_disconnect_count() == 0 {
        assert!(
            tokio::time::Instant::now() < deadline,
            "a connection loss must be recorded in the disconnect history"
        );
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        router.cloud_status().state,
        CloudState::Degraded,
        "the link must be degraded while the Host reconnects"
    );
    let recent = diagnostics.recent();
    assert!(
        recent
            .iter()
            .any(|error| error.code == "transport_connection_failed"),
        "the lost connection must stay in diagnostics: {recent:?}"
    );
    if malformed {
        assert!(
            recent
                .iter()
                .any(|error| error.code == "transport_frame_malformed"),
            "the malformed frame must have its own protocol diagnostic: {recent:?}"
        );
    }

    release_tx.send(()).await.unwrap();
    tokio::time::timeout(Duration::from_secs(10), reconnected_rx.recv())
        .await
        .expect("the Host must reconnect after the loss")
        .expect("reconnected signal");
    assert_eq!(
        router.recent_disconnect_count(),
        1,
        "one lost connection must count as one disconnect"
    );

    let _ = shutdown.send(true);
    runner.abort();
    relay.abort();
}

/// WIRE (WebSocket transport): "The contract is binary-only: a text message is
/// refused with close code 1003 (Unsupported Data)." Access enforces that rule
/// for its clients; the Host is the other peer of the same contract, so a relay
/// that sends a text frame must be refused, not silently ignored.
#[tokio::test]
async fn a_non_binary_relay_frame_is_refused_with_unsupported_data() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").expect("authority"),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        "host-1",
        HostIdentity::generate(),
    ));
    let diagnostics = Arc::new(Diagnostics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (close_tx, mut close_rx) = mpsc::channel::<Option<u16>>(1);

    let relay = tokio::spawn(async move {
        let (stream, _request) = listener.accept().await.expect("first accept");
        let mut socket = accept(stream).await;
        // Wait for the Host's ready publish so the text frame arrives on an
        // already established connection.
        while let Some(Ok(message)) = socket.next().await {
            if let Message::Binary(bytes) = message {
                let frame = Frame::decode(bytes.as_ref()).expect("client frame");
                if frame.kind == TYPE_PUBLISH {
                    break;
                }
            }
        }
        let _ = socket.send(Message::Text("{\"type\":1}".into())).await;
        let code = tokio::time::timeout(Duration::from_secs(5), async {
            while let Some(message) = socket.next().await {
                if let Ok(Message::Close(Some(close))) = message {
                    return Some(u16::from(close.code));
                }
            }
            None
        })
        .await
        .ok()
        .flatten();
        let _ = close_tx.send(code).await;
    });

    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = WsConfig {
        host: "127.0.0.1".into(),
        port,
        path: String::new(),
        username: "host:host-1".into(),
        password: "fixture".into(),
        tls: None,
    };
    let runner = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));

    let code = tokio::time::timeout(Duration::from_secs(10), close_rx.recv())
        .await
        .expect("the Host must refuse the non-binary frame")
        .expect("close signal");
    assert_eq!(
        code,
        Some(1003),
        "a text message must be refused with close code 1003 (WIRE)"
    );
    let recent = diagnostics.recent();
    assert!(
        recent
            .iter()
            .any(|error| error.code == "transport_frame_non_binary"),
        "the refusal must be visible in diagnostics: {recent:?}"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(3);
    while router.recent_disconnect_count() == 0 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert_eq!(
        router.recent_disconnect_count(),
        1,
        "refusing the connection must count as one disconnect"
    );

    let _ = shutdown.send(true);
    runner.abort();
    relay.abort();
}

async fn accept(
    stream: tokio::net::TcpStream,
) -> tokio_tungstenite::WebSocketStream<tokio::net::TcpStream> {
    #[allow(clippy::result_large_err)]
    tokio_tungstenite::accept_hdr_async(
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
    .expect("websocket upgrade")
}
