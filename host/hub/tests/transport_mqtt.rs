//! End-to-end MQTT plumbing against a local Mosquitto broker.

use std::io::{Read, Write};
use std::net::{TcpListener, TcpStream};
use std::process::{Child, Command, Stdio};
use std::sync::Arc;
use std::time::{Duration, Instant};

use prost::Message as _;
use rumqttc::v5::mqttbytes::QoS;
use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
use tokio::sync::watch;
use whalerein_hub::transport::crypto::HostIdentity;
use whalerein_hub::transport::mqtt::{self, MqttConfig};
use whalerein_hub::transport::router::{HostRouter, RELAY_VERSION};
use whalerein_hub::{AuthorityId, Hub, HubConfig, ServiceMode};
use whalerein_proto::{HostReady, HostRequest, HostResult, RequestKind};

struct Broker {
    child: Child,
    port: u16,
    _config: tempfile::TempDir,
}

impl Drop for Broker {
    fn drop(&mut self) {
        let _ = self.child.kill();
        let _ = self.child.wait();
    }
}

fn free_port() -> u16 {
    TcpListener::bind("127.0.0.1:0")
        .unwrap()
        .local_addr()
        .unwrap()
        .port()
}

fn start_broker() -> Broker {
    for attempt in 1..=3 {
        let port = free_port();
        let dir = tempfile::tempdir().unwrap();
        let config = dir.path().join("mosquitto.conf");
        let mut file = std::fs::File::create(&config).unwrap();
        writeln!(file, "listener {port} 127.0.0.1").unwrap();
        writeln!(file, "allow_anonymous true").unwrap();
        writeln!(file, "persistence false").unwrap();
        drop(file);
        let child = Command::new("mosquitto")
            .arg("-c")
            .arg(&config)
            .stderr(Stdio::piped())
            .spawn()
            .expect("mosquitto");
        let mut broker = Broker {
            child,
            port,
            _config: dir,
        };
        let deadline = Instant::now() + Duration::from_secs(10);
        loop {
            if let Some(status) = broker.child.try_wait().unwrap() {
                let mut log = String::new();
                broker
                    .child
                    .stderr
                    .take()
                    .unwrap()
                    .read_to_string(&mut log)
                    .unwrap();
                // The OS can assign the port to another process before Mosquitto binds.
                if attempt < 3 && log.contains("Address already in use") {
                    break;
                }
                panic!("Mosquitto exited before listening ({status}): {log}");
            }
            if TcpStream::connect(("127.0.0.1", port)).is_ok() {
                return broker;
            }
            assert!(
                Instant::now() < deadline,
                "Mosquitto did not open port {port}"
            );
            std::thread::sleep(Duration::from_millis(25));
        }
    }
    unreachable!("the final broker startup attempt reports its error");
}

async fn next_result(
    eventloop: &mut rumqttc::v5::EventLoop,
    request_id: &str,
) -> Option<HostResult> {
    loop {
        let event = tokio::time::timeout(Duration::from_secs(10), eventloop.poll())
            .await
            .ok()?
            .ok()?;
        if let Event::Incoming(Incoming::Publish(publish)) = event {
            let Ok(result) = HostResult::decode(publish.payload.as_ref()) else {
                continue;
            };
            if result.request_id == request_id {
                return Some(result);
            }
        }
    }
}

#[tokio::test]
async fn host_publishes_ready_and_answers_over_mqtt() {
    let broker = start_broker();
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = HostRouter::new(Arc::clone(&hub), "host-1", HostIdentity::generate());
    let (shutdown, shutdown_rx) = watch::channel(false);
    let config = MqttConfig {
        host: "127.0.0.1".into(),
        port: broker.port,
        client_id: "host-1".into(),
        username: String::new(),
        password: String::new(),
        keep_alive: Duration::from_secs(5),
        tls: None,
    };
    let mut options = MqttOptions::new("device-test", "127.0.0.1", broker.port);
    options.set_keep_alive(Duration::from_secs(5));
    let (client, mut eventloop) = AsyncClient::new(options, 16);
    client
        .subscribe("whalerein/v1/h/host-1/result", QoS::AtLeastOnce)
        .await
        .unwrap();
    tokio::time::timeout(Duration::from_secs(10), async {
        loop {
            if let Event::Incoming(Incoming::SubAck(ack)) = eventloop.poll().await.unwrap() {
                assert_eq!(
                    ack.return_codes,
                    vec![rumqttc::v5::mqttbytes::v5::SubscribeReasonCode::Success(
                        QoS::AtLeastOnce
                    )]
                );
                break;
            }
        }
    })
    .await
    .expect("result subscription");

    let task = tokio::spawn(mqtt::run(Arc::new(router), config, shutdown_rx));
    let announcement = next_result(&mut eventloop, "").await.expect("HostReady");
    let ready = HostReady::decode(announcement.result_body.as_slice()).unwrap();
    assert_eq!(ready.host_id, "host-1");
    assert!(ready.receive.is_some());

    let request = HostRequest {
        request_id: "mqtt-1".into(),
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
    client
        .publish(
            "whalerein/v1/h/host-1/request",
            QoS::AtLeastOnce,
            false,
            request.encode_to_vec(),
        )
        .await
        .unwrap();

    let result = next_result(&mut eventloop, "mqtt-1").await.expect("result");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    let _ = shutdown.send(true);
    let _ = tokio::time::timeout(Duration::from_secs(5), task).await;
}
