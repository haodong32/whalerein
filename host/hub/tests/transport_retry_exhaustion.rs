//! An unacknowledged reliable publish must recycle the connection instead of
//! leaking its pending budget forever.
//!
//! The loop itself is exercised: an in-process relay acknowledges the three
//! subscriptions (so the Host becomes ready and publishes HostReady) and then
//! never acknowledges a PUBLISH. The Host retries the same message id, drops
//! the entry once the attempt budget is exhausted, records a transport
//! diagnostic, and reconnects.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::runtime::CloudState;
use whalerein_hub::runtime::ErrorLayer;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

const TYPE_SUBSCRIBE: u8 = 1;
const TYPE_PUBLISH: u8 = 3;
const TYPE_ACK: u8 = 5;

/// The retry schedule in `transport::ws` for test-support builds; keeps the
/// retry-exhaustion path fast without sleeping for the production cadence.
const RETRY_MS: &str = "25";

#[tokio::test]
async fn exhausted_publish_recycles_the_connection() {
    std::env::set_var("WHALEREIN_HUB_TEST_PUBLISH_RETRY_MS", RETRY_MS);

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
    let (observed_tx, mut observed_rx) = mpsc::channel::<u64>(8);
    let (reconnected_tx, mut reconnected_rx) = mpsc::channel::<()>(1);

    let relay = tokio::spawn(async move {
        let (stream, _request) = listener.accept().await.expect("first accept");
        let mut socket = accept(stream).await;
        let mut subscribed = 0usize;
        let mut first_publishes = 0u64;
        let mut first_message_id = 0u64;
        // A while-let would stop at the first non-binary frame; the first
        // connection must ignore those and keep reading until the Host closes.
        #[allow(clippy::while_let_loop)]
        loop {
            match socket.next().await {
                Some(Ok(Message::Binary(bytes))) => {
                    let frame = Frame::decode(bytes.as_ref()).expect("client frame");
                    match frame.kind {
                        TYPE_SUBSCRIBE => {
                            subscribed += 1;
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
                            assert!(subscribed <= 3, "unexpected extra subscription");
                        }
                        TYPE_PUBLISH => {
                            if first_message_id == 0 {
                                first_message_id = frame.message_id;
                            }
                            if frame.message_id == first_message_id {
                                first_publishes += 1;
                            }
                            // Deliberately never acknowledge a publish.
                        }
                        _ => {}
                    }
                }
                // The Host recycled the connection after the retry budget.
                _ => break,
            }
        }
        observed_tx.send(first_publishes).await.unwrap();

        let (stream, _request) = listener.accept().await.expect("second accept");
        let mut socket = accept(stream).await;
        reconnected_tx.send(()).await.unwrap();
        // Hold the second connection open without acknowledging subscriptions
        // so the link stays degraded while the assertions run.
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

    let publishes = tokio::time::timeout(Duration::from_secs(15), observed_rx.recv())
        .await
        .expect("the Host must recycle the connection after retry exhaustion")
        .expect("publish count");
    tokio::time::timeout(Duration::from_secs(15), reconnected_rx.recv())
        .await
        .expect("the Host must reconnect after recycling")
        .expect("reconnect signal");

    // Over a live TCP WebSocket, a reliable publish is transmitted once (never
    // duplicated on the wire); failing to receive an ACK within the budget
    // recycles the connection instead of leaking pending bytes.
    assert_eq!(
        publishes, 1,
        "reliable publish must be sent once on a live TCP stream"
    );
    assert_eq!(
        router.cloud_status().state,
        CloudState::Degraded,
        "an exhausted reliable publish must degrade the link"
    );
    let recent = diagnostics.recent();
    assert!(
        recent
            .iter()
            .any(|error| error.code == "transport_publish_retry_exhausted"
                && error.layer == ErrorLayer::Transport),
        "retry exhaustion must remain a bounded transport diagnostic: {recent:?}"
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
