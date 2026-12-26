//! Control-queue overflow on the real `ws::run` loop.
//!
//! With a deliberately tiny control outbox, the Host overflows the queue and
//! recycles the connection. The overflow must be recorded as one bounded
//! transport diagnostic, the session alert already queued in the discarded
//! outbox must be carried to the replacement connection, and the Host-side
//! alert counters must account for the carried and replayed transition.

use std::sync::{Arc, Mutex};
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::observe::metrics::HubMetrics;
use whalerein_hub::observe::Diagnostics;
use whalerein_hub::runtime::ErrorLayer;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_proto::{HostResult, SessionAlertSignal};

const TYPE_PUBLISH: u8 = 3;
const TYPE_ACK: u8 = 5;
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

async fn serve(
    stream: tokio::net::TcpStream,
    connection: usize,
    events: mpsc::UnboundedSender<RelayEvent>,
    published: Arc<Mutex<Vec<(usize, String)>>>,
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
        let Some(Ok(Message::Binary(bytes))) = socket.next().await else {
            return;
        };
        let Ok(frame) = Frame::decode(bytes.as_ref()) else {
            return;
        };
        if frame.kind != TYPE_PUBLISH {
            continue;
        }
        published
            .lock()
            .unwrap()
            .push((connection, frame.channel.clone()));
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
                    return signal;
                }
            }
        }
    })
    .await
    .expect("the carried session alert was not published on the replacement connection")
}

#[tokio::test]
async fn overflow_reconnect_is_diagnosed_and_carries_the_queued_alert() {
    // Exercise the real overflow arm with a one-slot control queue instead of
    // filling the production 512-slot queue first.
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
    let (events_tx, mut events) = mpsc::unbounded_channel::<RelayEvent>();
    let published = Arc::new(Mutex::new(Vec::<(usize, String)>::new()));
    let relay = {
        let published = Arc::clone(&published);
        tokio::spawn(async move {
            let (first, _) = listener.accept().await.expect("first connection");
            let first_events = events_tx.clone();
            let first_published = Arc::clone(&published);
            let first_task =
                tokio::spawn(async move { serve(first, 1, first_events, first_published).await });
            let (second, _) = listener.accept().await.expect("replacement connection");
            serve(second, 2, events_tx, published).await;
            let _ = first_task.await;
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
    let mut task = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));

    wait_for_ready(&mut events, 1).await;

    // The alert is accepted by the one-slot queue; the control event that
    // follows overflows it. Both sends happen without yielding, so the alert is
    // still queued when the transport notices the overflow. A second producer
    // failure collapses into the same overflow reconnect and the same alert.
    assert_eq!(
        router.fixture_queue_session_alert(2),
        Ok(true),
        "the one-slot control outbox accepts the first alert"
    );
    assert_eq!(
        router.fixture_queue_event("device-1"),
        Err(()),
        "a full control outbox refuses the event and requests a reconnect"
    );
    assert_eq!(
        router.fixture_queue_event("device-1"),
        Err(()),
        "a second failure signals the same pending overflow"
    );

    wait_for_ready(&mut events, 2).await;
    let alert = wait_for_alert(&mut events, 2, 2).await;
    assert_eq!(alert.host_id, HOST_ID, "the carried signal is unchanged");

    // The recycled connection never carried the alert: it was still queued in
    // the discarded outbox and is re-published right after the replacement
    // HostReady.
    {
        let published = published.lock().unwrap();
        let on_first: Vec<_> = published
            .iter()
            .filter(|(connection, _)| *connection == 1)
            .map(|(_, channel)| channel.as_str())
            .collect();
        assert_eq!(
            on_first,
            vec!["host/host-1/result"],
            "only HostReady may be written on the recycled connection"
        );
        let on_second: Vec<_> = published
            .iter()
            .filter(|(connection, _)| *connection == 2)
            .map(|(_, channel)| channel.as_str())
            .collect();
        assert_eq!(
            on_second,
            vec!["host/host-1/result", "host/host-1/svc/alerts"],
            "the carried alert follows the replacement HostReady"
        );
    }

    // One overflow reconnect produces exactly one bounded diagnostic.
    let recent = diagnostics.recent();
    let overflow_errors: Vec<_> = recent
        .iter()
        .filter(|error| error.code == "transport_outbox_overflow")
        .collect();
    assert_eq!(
        overflow_errors.len(),
        1,
        "one overflow reconnect must record exactly one diagnostic: {recent:?}"
    );
    assert_eq!(overflow_errors[0].layer, ErrorLayer::Transport);
    assert!(
        !overflow_errors[0].message.contains("device-1"),
        "the diagnostic carries no identifier"
    );

    let rendered = metrics.render_prometheus();
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"carried\"} 1"),
        "the queued alert is counted once as carried:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"replayed\"} 1"),
        "the carried alert is counted once as replayed:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_session_alerts_total{disposition=\"retained\"} 0"),
        "a signal already accepted by the outbox was carried, not monitor-retained:\n{rendered}"
    );
    assert!(
        rendered.contains("whalerein_hub_errors_total 1"),
        "the overflow diagnostic is counted once:\n{rendered}"
    );

    let _ = shutdown.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(10), &mut task).await;
    relay.abort();
}
