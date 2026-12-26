//! Graceful shutdown disposition for transport-owned session alerts.
//!
//! A carried alert cannot be replayed once the Host is shutting down. The
//! shutdown path counts it as dropped and logs one bounded record instead of
//! silently losing it with the process. This drives the real `ws::run` loop:
//! an alert overflow is carried, the replacement connection cannot be made, and
//! shutdown then observes the carry.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_proto::HostResult;

const TYPE_PUBLISH: u8 = 3;
const TYPE_ACK: u8 = 5;
const HOST_ID: &str = "host-1";

async fn serve_first_connection(
    mut socket: tokio_tungstenite::WebSocketStream<tokio::net::TcpStream>,
    ready_tx: mpsc::Sender<()>,
    published: Arc<std::sync::Mutex<Vec<String>>>,
) {
    let mut ready_sent = false;
    while let Some(Ok(Message::Binary(bytes))) = socket.next().await {
        let Ok(frame) = Frame::decode(bytes.as_ref()) else {
            return;
        };
        if frame.kind != TYPE_PUBLISH {
            continue;
        }
        published.lock().unwrap().push(frame.channel.clone());
        let ack = Frame {
            kind: TYPE_ACK,
            message_id: frame.message_id,
            correlation: frame.channel.clone(),
            ..Frame::new(TYPE_ACK, frame.channel.clone())
        };
        let _ = socket
            .send(Message::Binary(ack.encode().unwrap().into()))
            .await;
        if !ready_sent
            && frame.channel == format!("host/{HOST_ID}/result")
            && HostResult::decode(frame.body.as_slice())
                .is_ok_and(|result| result.request_id.is_empty())
        {
            ready_sent = true;
            let _ = ready_tx.send(()).await;
        }
    }
}

/// On the hub5-era base, the carried alert is discarded when shutdown wins the
/// reconnect wait, but the dropped counter stays at zero. The contract is that
/// the transport-owned disposition is visible before the process exits.
#[tokio::test]
async fn graceful_shutdown_counts_a_carried_alert_as_dropped() {
    std::env::set_var("WHALEREIN_HUB_TEST_OUTBOUND_CAPACITY", "1");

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
    let (ready_tx, mut ready_rx) = mpsc::channel::<()>(1);
    let published = Arc::new(std::sync::Mutex::new(Vec::new()));
    let relay = {
        let published = Arc::clone(&published);
        tokio::spawn(async move {
            let (stream, _) = listener.accept().await.expect("first connection");
            // The replacement connection is made to fail immediately: the
            // carried alert then survives only through the shutdown path.
            drop(listener);
            #[allow(clippy::result_large_err)]
            let socket = tokio_tungstenite::accept_hdr_async(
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
                            tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                                ws::SUBPROTOCOL,
                            ),
                        );
                    }
                    Ok(response)
                },
            )
            .await
            .expect("websocket upgrade");
            serve_first_connection(socket, ready_tx, published).await;
        })
    };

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

    tokio::time::timeout(Duration::from_secs(10), ready_rx.recv())
        .await
        .expect("the Host must publish HostReady")
        .expect("ready signal");

    // A one-slot control outbox accepts the alert; the next control send
    // overflows it and recycles the connection. The queued alert is carried by
    // the transport to the replacement connection.
    assert_eq!(
        router.fixture_queue_session_alert(2),
        Ok(true),
        "the one-slot outbox accepts the alert"
    );
    assert_eq!(
        router.fixture_queue_event("device-1"),
        Err(()),
        "a full outbox refuses the event and requests a reconnect"
    );
    assert_eq!(
        router.fixture_queue_event("device-1"),
        Err(()),
        "a second failure signals the same pending overflow"
    );
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while !metrics
        .render_prometheus()
        .contains("whalerein_hub_session_alerts_total{disposition=\"carried\"} 1")
    {
        assert!(
            tokio::time::Instant::now() < deadline,
            "the alert must be carried out of the recycled outbox"
        );
        tokio::time::sleep(Duration::from_millis(5)).await;
    }

    shutdown.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(5), &mut runner).await;
    runner.abort();
    relay.abort();

    // The alert never reached a replacement connection: the single-slot first
    // connection carried only HostReady, and the replacement connect failed.
    assert_eq!(
        *published.lock().unwrap(),
        vec![format!("host/{HOST_ID}/result")],
        "only HostReady may be written on the recycled connection"
    );
    assert!(
        diagnostics
            .recent()
            .iter()
            .any(|error| error.code == "transport_outbox_overflow"),
        "the overflow reconnect remains diagnosed"
    );
    assert!(
        !diagnostics
            .recent()
            .iter()
            .any(|error| error.code == "transport_shutdown_alerts_dropped"),
        "an expected shutdown disposition is a warning and counter, not an error diagnostic"
    );
    let rendered = metrics.render_prometheus();
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"carried\"} 1"),
        "the alert was carried:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"replayed\"} 0"),
        "the carried alert never reached a replacement connection:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"dropped\"} 1"),
        "the dropped counter is exposed on /metrics:\n{rendered}"
    );
    assert!(
        !rendered.contains(HOST_ID),
        "the counters carry no host identifier:\n{rendered}"
    );
}
