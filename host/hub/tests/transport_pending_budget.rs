//! Unacknowledged-publish byte-budget exhaustion on the real `ws::run` loop.
//!
//! The Host caps unacknowledged payload bytes at 8 MiB. When `remember_pending`
//! refuses a publish, the link must degrade and reconnect, and operators must
//! be able to tell budget exhaustion apart from a network loss: one bounded
//! `transport_pending_budget_exhausted` transport diagnostic, no identifiers,
//! and the refused frame is not written to the socket.

use std::sync::Arc;
use std::time::Duration;

use futures_util::StreamExt;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::runtime::{CloudState, ErrorLayer};
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

const TYPE_PUBLISH: u8 = 3;
const HOST_ID: &str = "host-1";

#[tokio::test]
async fn pending_budget_exhaustion_is_diagnosed_and_degrades_the_link() {
    // Exercise the budget-exhaustion arm without filling 8 MiB first.
    std::env::set_var("WHALEREIN_HUB_TEST_PENDING_BYTES", "1");

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        HOST_ID,
        HostIdentity::generate(),
    ));
    let diagnostics = Arc::new(Diagnostics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));
    let metrics = Arc::new(HubMetrics::new());
    router.set_hub_metrics(Arc::clone(&metrics));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (connected_tx, mut connected_rx) = mpsc::channel::<()>(1);
    let (closed_tx, mut closed_rx) = mpsc::channel::<usize>(1);
    let relay = tokio::spawn(async move {
        let (stream, _) = listener.accept().await.expect("first connection");
        // Drop the listener so the replacement connect attempt fails at once
        // instead of waiting on a second handshake during cleanup.
        drop(listener);
        let mut socket = accept(stream).await;
        connected_tx.send(()).await.unwrap();
        let mut publishes = 0usize;
        while let Some(message) = socket.next().await {
            if let Ok(Message::Binary(bytes)) = message {
                if let Ok(frame) = Frame::decode(bytes.as_ref()) {
                    if frame.kind == TYPE_PUBLISH {
                        publishes += 1;
                    }
                }
            }
        }
        let _ = closed_tx.send(publishes).await;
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
    let mut runner = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));

    tokio::time::timeout(Duration::from_secs(10), connected_rx.recv())
        .await
        .expect("the Host must connect to the relay")
        .expect("connected signal");

    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    let mut diagnosed = false;
    while tokio::time::Instant::now() < deadline {
        if diagnostics
            .recent()
            .iter()
            .any(|error| error.code == "transport_pending_budget_exhausted")
        {
            diagnosed = true;
            break;
        }
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    let _ = shutdown.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut runner).await;
    runner.abort();
    let publishes = tokio::time::timeout(Duration::from_secs(5), closed_rx.recv())
        .await
        .ok()
        .flatten();
    relay.abort();

    let recent = diagnostics.recent();
    let budget_errors: Vec<_> = recent
        .iter()
        .filter(|error| error.code == "transport_pending_budget_exhausted")
        .collect();
    assert!(
        diagnosed && budget_errors.len() == 1,
        "one budget-exhausted HostReady attempt must record exactly one diagnostic: {recent:?}"
    );
    assert_eq!(budget_errors[0].layer, ErrorLayer::Transport);
    assert_eq!(
        budget_errors[0].message,
        "the unacknowledged publish byte budget was exhausted; recycling the connection"
    );
    assert!(
        !budget_errors[0].message.contains(HOST_ID)
            && !budget_errors[0].message.contains("fixture")
            && !budget_errors[0].message.contains("device"),
        "the diagnostic carries no identifier"
    );
    assert_eq!(
        publishes,
        Some(0),
        "a HostReady refused by the budget must not be written to the socket"
    );
    assert_eq!(
        router.cloud_status().state,
        CloudState::Degraded,
        "budget exhaustion must degrade the link"
    );
    let rendered = metrics.render_prometheus();
    assert!(
        rendered.contains("whalerein_hub_errors_total "),
        "the diagnostic increments the error counter:\n{rendered}"
    );
    assert!(
        !rendered.contains(HOST_ID),
        "the counters carry no host identifier:\n{rendered}"
    );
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
