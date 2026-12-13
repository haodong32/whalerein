//! End-to-end WebSocket plumbing against an in-process relay.

use std::sync::Arc;
use std::time::Duration;

use futures_util::{SinkExt, StreamExt};
use prost::Message as _;
use tokio::sync::{mpsc, watch};
use tokio_tungstenite::tungstenite::Message;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::{HostRouter, RELAY_VERSION};
use whalerein_hub::transport::ws::{self, Frame, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_proto::{HostReady, HostRequest, HostResult, RequestKind};

const TYPE_SUBSCRIBE: u8 = 1;
const TYPE_PUBLISH: u8 = 3;
const TYPE_DELIVER: u8 = 4;
const TYPE_ACK: u8 = 5;

#[tokio::test]
async fn host_publishes_ready_and_answers_over_websocket() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = HostRouter::new(Arc::clone(&hub), "host-1", HostIdentity::generate());

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (results_tx, mut results_rx) = mpsc::channel::<HostResult>(8);
    let (deliver_tx, mut deliver_rx) = mpsc::channel::<HostRequest>(1);

    let relay = tokio::spawn(async move {
        let (stream, _request) = listener.accept().await.expect("accept");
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
        let mut subscribed = 0;
        loop {
            tokio::select! {
                message = socket.next() => {
                    let Some(Ok(Message::Binary(bytes))) = message else { return };
                    let frame = Frame::decode(bytes.as_ref()).expect("client frame");
                    match frame.kind {
                        TYPE_SUBSCRIBE => {
                            subscribed += 1;
                            let ack = Frame {
                                kind: TYPE_ACK, message_id: frame.message_id,
                                correlation: frame.channel.clone(),
                                ..Frame::new(TYPE_ACK, frame.channel.clone())
                            };
                            socket.send(Message::Binary(ack.encode().unwrap().into())).await.unwrap();
                            if subscribed == 3 {
                                // The Host answers a pending query below; nothing
                                // else is injected before its ready announcement.
                            }
                        }
                        TYPE_PUBLISH => {
                            let ack = Frame {
                                kind: TYPE_ACK, message_id: frame.message_id,
                                correlation: frame.channel.clone(),
                                ..Frame::new(TYPE_ACK, frame.channel.clone())
                            };
                            socket.send(Message::Binary(ack.encode().unwrap().into())).await.unwrap();
                            if let Ok(result) = HostResult::decode(frame.body.as_slice()) {
                                let _ = results_tx.send(result).await;
                            }
                        }
                        TYPE_ACK => {}
                        _ => {}
                    }
                }
                Some(request) = deliver_rx.recv() => {
                    let frame = Frame {
                        kind: TYPE_DELIVER,
                        message_id: 77,
                        ..Frame::new(TYPE_DELIVER, "host/host-1/request")
                    };
                    let mut frame = frame;
                    frame.body = request.encode_to_vec();
                    socket.send(Message::Binary(frame.encode().unwrap().into())).await.unwrap();
                }
            }
        }
    });

    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = WsConfig {
        host: "127.0.0.1".into(),
        port,
        client_id: "host-1".into(),
        username: "host:host-1".into(),
        password: "fixture".into(),
        keep_alive: Duration::from_secs(5),
        tls: None,
    };
    let mut task = tokio::spawn(ws::run(Arc::new(router), config, shutdown_rx));

    let announcement = tokio::select! {
        result = tokio::time::timeout(Duration::from_secs(10), results_rx.recv()) => {
            result.expect("HostReady timeout").expect("HostReady")
        }
        task_result = &mut task => panic!("transport exited early: {task_result:?}"),
    };
    let ready = HostReady::decode(announcement.result_body.as_slice()).unwrap();
    assert_eq!(ready.host_id, "host-1");
    assert!(ready.receive.is_some());
    assert!(announcement.request_id.is_empty());

    let request = HostRequest {
        request_id: "ws-1".into(),
        host_id: "host-1".into(),
        device_id: "phone".into(),
        kind: RequestKind::Query as i32,
        channel_id: "missing-channel".into(),
        body: vec![1],
        protocol_version: whalerein_proto::PROTOCOL_VERSION,
        relay_version: RELAY_VERSION,
        expires_at_unix_ms: whalerein_hub::util::now_unix_ms() + 30_000,
        ..Default::default()
    };
    deliver_tx.send(request).await.unwrap();
    let result = tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            let result = results_rx.recv().await.expect("query result");
            if result.request_id == "ws-1" {
                return result;
            }
        }
    })
    .await
    .expect("query result timeout");
    assert_eq!(result.request_id, "ws-1");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    shutdown.send(true).unwrap();
    let _ = tokio::time::timeout(Duration::from_secs(10), task).await;
    relay.abort();
}
