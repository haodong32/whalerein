//! Shutdown responsiveness while the relay handshake is blackholed.

use std::sync::Arc;
use std::time::{Duration, Instant};

use tokio::sync::{mpsc, watch};
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::router::HostRouter;
use whalerein_hub::transport::ws::{self, WsConfig};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};

/// `run` is documented to run until `shutdown` changes. A network that
/// blackholes the TCP/TLS/WebSocket handshake must not hold quit for the
/// connect bound: the shutdown signal has to interrupt an in-flight handshake.
#[tokio::test]
async fn shutdown_interrupts_a_blackholed_handshake() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(
        Arc::clone(&hub),
        "host-1",
        HostIdentity::generate(),
    ));

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let port = listener.local_addr().unwrap().port();
    let (accepted_tx, mut accepted_rx) = mpsc::channel::<()>(1);
    // Accept the connection and then never answer: the client handshake waits
    // until its connect bound expires.
    let blackhole = tokio::spawn(async move {
        let Ok((stream, _peer)) = listener.accept().await else {
            return;
        };
        let _ = accepted_tx.send(()).await;
        tokio::time::sleep(Duration::from_secs(30)).await;
        drop(stream);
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
    let task = tokio::spawn(ws::run(Arc::clone(&router), config, shutdown_rx));
    tokio::time::timeout(Duration::from_secs(5), accepted_rx.recv())
        .await
        .expect("the transport reaches the blackholed peer")
        .expect("blackhole reports the accepted connection");

    let started = Instant::now();
    shutdown.send(true).unwrap();
    let result = tokio::time::timeout(Duration::from_secs(1), task)
        .await
        .expect("shutdown must interrupt the in-flight handshake")
        .expect("transport task");
    assert!(
        result.is_ok(),
        "a clean shutdown must return Ok, got {result:?}"
    );
    assert!(
        started.elapsed() < Duration::from_secs(1),
        "shutdown took {:?}",
        started.elapsed()
    );
    blackhole.abort();
}
