//! Outbound MQTT 5 client for the Host relay.
//!
//! The Host opens one connection and no listener. Access publishes
//! `HostRequest` messages on the Host request topic; this loop routes them and
//! publishes `HostResult` on the result topic. Connection loss is retried with
//! backoff; channel state is cleared so a replacement connection can never
//! revive an old observation.

use std::time::Duration;

use prost::Message as _;
use rumqttc::v5::mqttbytes::{v5::PublishProperties, QoS};
use rumqttc::v5::{AsyncClient, Event, Incoming, MqttOptions};
use rumqttc::{NetworkOptions, Transport};
use std::sync::Arc;
use tokio::sync::{watch, Semaphore};
use whalerein_proto::{HostReady, HostRequest, HostResult, OnlineStatus, RequestKind};

use crate::observe::logging::{self, LogFields};

use super::router::HostRouter;

mod client_leases;
use client_leases::{ClientLeases, LeaseRegistration};

fn receive_packet_bytes() -> u32 {
    whalerein_proto::default_transport_profile_values().packet_bytes
}

fn outgoing_epoch() -> u32 {
    super::router::relay_version()
}

/// Default number of attachment (and other request) handlers that may run off
/// the MQTT event loop at once.
const DEFAULT_REQUEST_CONCURRENCY: usize = 8;

fn parse_request_concurrency(raw: Option<&str>) -> usize {
    raw.map(str::trim)
        .and_then(|value| value.parse::<usize>().ok())
        .filter(|value| *value > 0)
        .unwrap_or(DEFAULT_REQUEST_CONCURRENCY)
}

fn request_concurrency() -> usize {
    parse_request_concurrency(
        std::env::var("WHALEREIN_HUB_ATTACHMENT_CONCURRENCY")
            .ok()
            .as_deref(),
    )
}

/// Await one task while holding a concurrency permit.
///
/// The MQTT loop must keep polling keepalives and presence while a slow upload
/// runs, so every inbound request is dispatched to its own task. The semaphore
/// bounds how many run at once; excess requests wait instead of starving MQTT.
async fn run_with_permit<T>(
    permits: Arc<Semaphore>,
    task: impl std::future::Future<Output = T>,
) -> T {
    let _permit = permits.acquire_owned().await;
    task.await
}

struct QueryReply {
    request_id: String,
    expires_at_unix_ms: i64,
    broker_deadline: Option<tokio::time::Instant>,
}

impl QueryReply {
    fn properties(self) -> Option<PublishProperties> {
        let remaining_ms = self
            .expires_at_unix_ms
            .saturating_sub(crate::util::now_unix_ms());
        if remaining_ms <= 0 {
            return None;
        }
        let remaining = Duration::from_millis(remaining_ms as u64);
        let remaining = self.broker_deadline.map_or(remaining, |deadline| {
            remaining.min(deadline.saturating_duration_since(tokio::time::Instant::now()))
        });
        if remaining.is_zero() {
            return None;
        }
        let seconds = remaining.as_secs() + u64::from(remaining.subsec_nanos() != 0);
        Some(PublishProperties {
            correlation_data: Some(self.request_id.into_bytes().into()),
            message_expiry_interval: Some(u32::try_from(seconds).unwrap_or(u32::MAX)),
            ..PublishProperties::default()
        })
    }
}

/// One MQTT endpoint. Credentials stay in memory and never appear in logs.
#[derive(Clone)]
pub struct MqttConfig {
    pub host: String,
    pub port: u16,
    pub client_id: String,
    pub username: String,
    pub password: String,
    pub keep_alive: Duration,
    pub tls: Option<Transport>,
}

impl std::fmt::Debug for MqttConfig {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("MqttConfig")
            .field("host", &self.host)
            .field("port", &self.port)
            .field("client_id", &self.client_id)
            .field("tls", &self.tls.is_some())
            .finish_non_exhaustive()
    }
}

/// TLS using a deployment-provided CA bundle and system trust.
pub fn tls_with_ca(ca: Vec<u8>) -> Transport {
    tls_with_ca_alpn(ca, None)
}

/// TLS transport with an explicit ALPN protocol (the Cloud ingress routes
/// `mqtt` ALPN to the regional broker).
pub fn tls_with_ca_alpn(ca: Vec<u8>, alpn: Option<Vec<Vec<u8>>>) -> Transport {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_pemfile::certs(&mut ca.as_slice()).flatten());
    Transport::Tls(hybrid_tls(roots, alpn.unwrap_or_default()).into())
}

/// TLS for Cloud ingress using the platform trust store and MQTT ALPN.
pub fn tls_with_native_roots_alpn() -> Result<Transport, String> {
    let roots = native_tls_roots();
    if roots.is_empty() {
        return Err("No platform TLS root certificates are available for Cloud MQTT".into());
    }
    Ok(Transport::Tls(
        hybrid_tls(roots, vec![b"mqtt".to_vec()]).into(),
    ))
}

pub(super) fn native_tls_roots() -> rustls::RootCertStore {
    let mut roots = rustls::RootCertStore::empty();
    roots.add_parsable_certificates(rustls_native_certs::load_native_certs().certs);
    roots
}

pub(super) fn hybrid_tls(roots: rustls::RootCertStore, alpn: Vec<Vec<u8>>) -> rustls::ClientConfig {
    let mut provider = rustls::crypto::aws_lc_rs::default_provider();
    provider.kx_groups = vec![rustls::crypto::aws_lc_rs::kx_group::X25519MLKEM768];
    let mut config = rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13])
        .expect("the AWS-LC provider supports TLS 1.3")
        .with_root_certificates(roots)
        .with_no_client_auth();
    config.alpn_protocols = alpn;
    config
}

/// TLS configuration for external S3-compatible object storage presigned URLs.
///
/// Storage providers (such as Tencent COS or AWS S3) may not negotiate
/// `X25519MLKEM768`; all object bodies are already end-to-end encrypted by the
/// WhaleRein hybrid PQ envelope before upload.
pub(super) fn provider_tls(roots: rustls::RootCertStore) -> rustls::ClientConfig {
    let provider = rustls::crypto::aws_lc_rs::default_provider();
    rustls::ClientConfig::builder_with_provider(Arc::new(provider))
        .with_protocol_versions(&[&rustls::version::TLS13, &rustls::version::TLS12])
        .expect("the AWS-LC provider supports TLS 1.3 and TLS 1.2")
        .with_root_certificates(roots)
        .with_no_client_auth()
}

#[derive(Debug, thiserror::Error)]
pub enum MqttError {
    #[error("mqtt broker rejected the Host credential")]
    CredentialRejected,
    #[error("mqtt client failed: {0}")]
    Client(String),
}

pub fn topics(host_id: &str) -> Topics {
    Topics::new(host_id)
}

#[derive(Clone, Debug)]
pub struct Topics {
    pub request: String,
    pub result: String,
    pub event: String,
    pub self_status_request: String,
    pub self_status_reply: String,
    pub presence: String,
}

impl Topics {
    pub fn new(host_id: &str) -> Self {
        Self {
            request: format!("whalerein/v1/h/{host_id}/request"),
            result: format!("whalerein/v1/h/{host_id}/result"),
            event: format!("whalerein/v1/h/{host_id}/event"),
            self_status_request: format!("whalerein/v1/h/{host_id}/svc/self-status/request"),
            self_status_reply: format!("whalerein/v1/h/{host_id}/svc/self-status/reply"),
            presence: format!("whalerein/v1/h/{host_id}/presence"),
        }
    }
}

fn outbound_message(
    outbound: super::router::Outbound,
    host_id: &str,
    event_topic: &str,
) -> (String, QoS, Vec<u8>) {
    match outbound {
        super::router::Outbound::Event { envelope, .. } => (
            event_topic.to_string(),
            QoS::AtLeastOnce,
            envelope.encode_to_vec(),
        ),
        super::router::Outbound::Live {
            device_id,
            envelope,
            ..
        } => (
            format!("whalerein/v1/h/{host_id}/d/{device_id}/live"),
            QoS::AtMostOnce,
            envelope.encode_to_vec(),
        ),
    }
}

#[derive(serde::Deserialize)]
struct PresenceEvent {
    event: String,
    device_id: String,
    connection_ref: String,
}

impl PresenceEvent {
    fn closed_connection(bytes: &[u8]) -> Option<Self> {
        let notice: Self = serde_json::from_slice(bytes).ok()?;
        (notice.event == "connection_closed").then_some(notice)
    }
}

fn summary_due(elapsed: Duration, changed: bool) -> bool {
    elapsed >= Duration::from_secs(30) || (changed && elapsed >= Duration::from_secs(1))
}

/// Whether a broker acknowledgement refused one of this Host's QoS 1 publishes
/// for quota (`0x97`). Every other reason code keeps its previous behavior.
fn publish_refused_for_quota(packet: &Incoming) -> bool {
    use rumqttc::v5::mqttbytes::v5::{PubAckReason, PubRecReason};
    match packet {
        Incoming::PubAck(ack) => ack.reason == PubAckReason::QuotaExceeded,
        Incoming::PubRec(rec) => rec.reason == PubRecReason::QuotaExceeded,
        _ => false,
    }
}

/// Run the MQTT transport until `shutdown` changes.
pub async fn run(
    router: Arc<HostRouter>,
    config: MqttConfig,
    mut shutdown: watch::Receiver<bool>,
) -> Result<(), MqttError> {
    let revocation_router = Arc::downgrade(&router);
    let mut revocations = tokio::task::JoinSet::new();
    revocations.spawn(async move {
        let mut retry = tokio::time::interval(Duration::from_secs(2));
        retry.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            retry.tick().await;
            let Some(router) = revocation_router.upgrade() else {
                break;
            };
            router.flush_owner_revocations().await;
        }
    });
    let permits = Arc::new(Semaphore::new(request_concurrency()));
    let mut requests = tokio::task::JoinSet::new();
    let topics = Topics::new(router.host_id());
    let mut reconnecting = false;
    // One outage produces one diagnostic, not one per retry attempt.
    let mut reported_connection_failure = false;
    loop {
        if *shutdown.borrow() {
            return Ok(());
        }
        // A channel is scoped to the broker connection that authenticated it.
        // Clear the previous connection's channels and watches before any new
        // connection can be mistaken for them. The first connection owns no
        // earlier state.
        if reconnecting {
            router.reset_connection();
        }
        reconnecting = true;
        let mut options = MqttOptions::new(&config.client_id, &config.host, config.port);
        options.set_keep_alive(config.keep_alive);
        options.set_clean_start(false);
        // Access forwards inline requests up to this advertised limit. Keep
        // rumqttc's parser on the same budget so it accepts those requests.
        options.set_max_packet_size(Some(receive_packet_bytes()));
        if !config.username.is_empty() {
            options.set_credentials(&config.username, &config.password);
        }
        if let Some(transport) = config.tls.clone() {
            options.set_transport(transport);
        }
        let mut network_options = NetworkOptions::new();
        network_options.set_tcp_nodelay(true);
        options.set_network_options(network_options);
        let (client, mut eventloop) = AsyncClient::new(options, 64);
        const OUTBOUND_CAPACITY: usize = 512;
        let (outbound_tx, mut outbound_rx) = tokio::sync::mpsc::channel(OUTBOUND_CAPACITY);
        let outbound_overflow = Arc::new(tokio::sync::Notify::new());
        router.set_outbox(outbound_tx, outbound_overflow.clone());
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        let preview_trace = router.fixture_outbox_preview_trace();
        // One stable generation identifies this broker connection; every
        // HostReady advertisement for it (connect, presence, closing) reuses
        // it while a reconnect mints the next monotonic value.
        let connection_generation = super::router::next_receive_generation();
        let mut ready = false;
        let mut client_leases = ClientLeases::default();
        let mut presence = tokio::time::interval(Duration::from_millis(1500));
        let mut last_presence = None;
        let mut last_counts = (0, 0);
        let mut graceful_shutdown = false;
        presence.set_missed_tick_behavior(tokio::time::MissedTickBehavior::Skip);
        loop {
            tokio::select! {
                // `EventLoop::poll` is not cancellation-safe while it is still
                // establishing the connection: the partially built connection
                // lives in that future, so dropping it aborts the TCP session.
                // Keep every other branch disabled until this connection is
                // authenticated; otherwise a presence tick or a finishing
                // request handler can cancel the handshake mid-connect.
                _ = requests.join_next(), if ready && !requests.is_empty() => {}
                _ = outbound_overflow.notified() => {
                    router.note_cloud_lost();
                    break;
                }
                Some(outbound) = outbound_rx.recv(), if ready => {
                    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                    let publication = preview_trace.as_ref().and_then(|trace| trace.dequeue());
                    let (topic, qos, body) = outbound_message(outbound, router.host_id(), &topics.event);
                    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                    let wire_bytes = body.len();
                    // The current task polls the event loop. Waiting for its
                    // own publish queue to drain would stall the connection.
                    let accepted = client.try_publish(topic, qos, false, body).is_ok();
                    #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                    if let Some(publication) = publication {
                        publication.published(wire_bytes, accepted);
                    }
                    if !accepted && qos == QoS::AtLeastOnce {
                        router.note_cloud_lost();
                        break;
                    }
                }
                _ = shutdown.changed() => {
                    if *shutdown.borrow() {
                        graceful_shutdown = true;
                        break;
                    }
                }
                _ = presence.tick(), if ready => {
                    // Release channels (and their watches) once a disconnected
                    // Device's channel expires, even if no new handshake arrives.
                    router.prune_expired();
                    let now = tokio::time::Instant::now();
                    let counts = router.presence_counts();
                    if last_presence.is_none_or(|last| {
                        summary_due(now.duration_since(last), counts != last_counts)
                    }) {
                        let ready_body = host_ready(&router, false, connection_generation);
                        last_counts = (ready_body.agent_count, ready_body.connected_clients);
                        last_presence = Some(now);
                        let result = HostResult {
                            request_id: String::new(),
                            host_id: router.host_id().to_string(),
                            status: OnlineStatus::Succeeded as i32,
                            result_body: ready_body.encode_to_vec(),
                            protocol_version: super::router::APPLICATION_PROTOCOL,
                            relay_version: outgoing_epoch(),
                            completed_at_unix_ms: crate::util::now_unix_ms(),
                            ..Default::default()
                        };
                        let _ = client
                            .publish(&topics.result, QoS::AtLeastOnce, false, result.encode_to_vec())
                            .await;
                    }
                }
                event = eventloop.poll() => {
                    match event {
                        Ok(Event::Incoming(Incoming::ConnAck(_))) => {
                            // The Host is connected but has not yet replayed
                            // the authoritative revocations for this broker
                            // connection. Fence handshakes before subscribing.
                            router.note_broker_connected();
                            if let Err(error) = client.subscribe(&topics.request, QoS::AtLeastOnce).await {
                                return Err(MqttError::Client(error.to_string()));
                            }
                            let _ = client.subscribe(&topics.self_status_request, QoS::AtLeastOnce).await;
                            if let Err(error) = client.subscribe(&topics.presence, QoS::AtLeastOnce).await {
                                return Err(MqttError::Client(error.to_string()));
                            }
                            ready = true;
                            reported_connection_failure = false;
                            router.note_cloud_ready();
                            let ready_body = host_ready(&router, false, connection_generation);
                            last_counts = (ready_body.agent_count, ready_body.connected_clients);
                            last_presence = Some(tokio::time::Instant::now());
                            let result = HostResult {
                                request_id: String::new(),
                                host_id: router.host_id().to_string(),
                                status: OnlineStatus::Succeeded as i32,
                                result_body: ready_body.encode_to_vec(),
                                protocol_version: super::router::APPLICATION_PROTOCOL,
                                relay_version: outgoing_epoch(),
                                completed_at_unix_ms: crate::util::now_unix_ms(),
                                ..Default::default()
                            };
                            if client
                                .publish(&topics.result, QoS::AtLeastOnce, false, result.encode_to_vec())
                                .await
                                .is_err()
                            {
                                // The broker error can carry an endpoint, so
                                // log only its bounded class.
                                logging::warn(
                                    LogFields::new("transport", "ready_publish_failed")
                                        .with_error_code("transport_ready_publish_failed"),
                                    "the HostReady announcement could not be published",
                                );
                                router.record_transport_error(
                                    "transport_ready_publish_failed",
                                    "the HostReady announcement could not be published",
                                );
                            }
                        }
                        Ok(Event::Incoming(Incoming::Publish(publish))) => {
                            if publish.topic == topics.presence {
                                if let Some(notice) = PresenceEvent::closed_connection(&publish.payload) {
                                    router.close_device_connection(&notice.device_id, &notice.connection_ref);
                                } else {
                                    client_leases.expire(&publish.payload);
                                }
                                continue;
                            }
                            if publish.topic == topics.request
                                || publish.topic == topics.self_status_request
                            {
                                let Ok(request) = HostRequest::decode(publish.payload.as_ref()) else {
                                    continue;
                                };
                                // Revocation replay is a control-plane batch:
                                // apply notices in receive order on the loop
                                // so a final notice can never overtake an
                                // earlier one and open the fence early.
                                if RequestKind::try_from(request.kind)
                                    == Ok(RequestKind::Revocation)
                                {
                                    if let Some(result) = router.handle(request).await {
                                        let _ = client
                                            .publish(
                                                &topics.result,
                                                QoS::AtLeastOnce,
                                                false,
                                                result.encode_to_vec(),
                                            )
                                            .await;
                                    }
                                    continue;
                                }
                                // Never run any other request inline: a 16 MiB
                                // attachment upload can take tens of seconds on
                                // a slow uplink and would stop the
                                // keepalive/presence polling.
                                let router = Arc::clone(&router);
                                let client = client.clone();
                                let permits = Arc::clone(&permits);
                                let result_topic = if publish.topic == topics.self_status_request {
                                    topics.self_status_reply.clone()
                                } else {
                                    topics.result.clone()
                                };
                                let query_reply = if matches!(
                                    RequestKind::try_from(request.kind),
                                    Ok(RequestKind::Query | RequestKind::Handshake)
                                ) {
                                    let broker_deadline = publish.properties
                                        .as_ref()
                                        .and_then(|properties| properties.message_expiry_interval)
                                        .map(|seconds| tokio::time::Instant::now() + Duration::from_secs(seconds.into()));
                                    Some(QueryReply {
                                        request_id: request.request_id.clone(),
                                        expires_at_unix_ms: request.expires_at_unix_ms,
                                        broker_deadline,
                                    })
                                } else {
                                    None
                                };
                                #[cfg(feature = "test-support")]
                                let publish_pair_commit = request.kind == RequestKind::PairingAuthorize as i32;
                                // Track before spawning so expiry also covers a command
                                // that is still waiting for a handler permit.
                                let lease = match client_leases.track(&request) {
                                    LeaseRegistration::Tracked(active) => Some(active),
                                    // Keep the original result authoritative. A replayed
                                    // ciphertext fails its nonce check, and a repeated COMMIT
                                    // can arrive while its first acknowledgement is in flight.
                                    LeaseRegistration::InFlight => continue,
                                    LeaseRegistration::Untracked => None,
                                };
                                requests.spawn(async move {
                                    let changed = lease.as_ref().map(|active| active.subscribe());
                                    let Some(result) = run_with_permit(
                                        permits, router.handle_with_client_lease(request, changed),
                                    ).await
                                    else {
                                        return;
                                    };
                                    #[cfg(feature = "test-support")]
                                    if query_reply.is_none() {
                                        if router.fixture_suppress_reply(&result) {
                                            return;
                                        }
                                        if publish_pair_commit {
                                            router.fixture_hold_pair_commit_reply(&result).await;
                                        }
                                    }
                                    if let Some(query_reply) = query_reply {
                                        if let Some(properties) = query_reply.properties() {
                                            let _ = client
                                                .publish_with_properties(
                                                    &result_topic,
                                                    QoS::AtLeastOnce,
                                                    false,
                                                    result.encode_to_vec(),
                                                    properties,
                                                )
                                                .await;
                                        }
                                    } else {
                                        let _ = client
                                            .publish(
                                                &result_topic,
                                                QoS::AtLeastOnce,
                                                false,
                                                result.encode_to_vec(),
                                            )
                                            .await;
                                    }
                                });
                            }
                        }
                        Ok(Event::Incoming(packet)) if publish_refused_for_quota(&packet) => {
                            // A quota refusal is a cost-control outcome, not a
                            // broken link: count it, keep the connection and
                            // credentials, and let the next reset make room.
                            let total = router.record_quota_rejected_publish();
                            logging::warn(
                                LogFields::new("transport", "publish_quota_exceeded")
                                    .with_error_code("transport_publish_quota_exceeded"),
                                &format!(
                                    "the broker rejected a relay publish: quota exceeded total={total}"
                                ),
                            );
                        }
                        Ok(_) => {}
                        Err(error) => {
                            use rumqttc::v5::mqttbytes::v5::{ConnectReturnCode, DisconnectReasonCode};
                            if router.requires_cloud_credentials()
                                && matches!(
                                    error,
                                    rumqttc::v5::ConnectionError::ConnectionRefused(
                                        ConnectReturnCode::BadUserNamePassword | ConnectReturnCode::NotAuthorized
                                    ) | rumqttc::v5::ConnectionError::MqttState(
                                        rumqttc::v5::StateError::ServerDisconnect {
                                            reason_code: DisconnectReasonCode::NotAuthorized,
                                            ..
                                        }
                                    )
                                )
                            {
                                return Err(MqttError::CredentialRejected);
                            }
                            logging::warn(
                                LogFields::new("transport", "connection_failed")
                                    .with_error_code("transport_connection_failed"),
                                &format!(
                                    "the relay MQTT connection failed class={}",
                                    mqtt_error_class(&error)
                                ),
                            );
                            router.note_cloud_lost();
                            if !reported_connection_failure {
                                router.record_transport_error(
                                    "transport_connection_failed",
                                    "the relay connection failed; retrying",
                                );
                                reported_connection_failure = true;
                            }
                            break;
                        }
                    }
                }
            }
        }
        if graceful_shutdown {
            if ready {
                let closing = HostResult {
                    request_id: String::new(),
                    host_id: router.host_id().to_string(),
                    status: OnlineStatus::Succeeded as i32,
                    result_body: host_ready(&router, true, connection_generation).encode_to_vec(),
                    protocol_version: super::router::APPLICATION_PROTOCOL,
                    relay_version: outgoing_epoch(),
                    completed_at_unix_ms: crate::util::now_unix_ms(),
                    ..Default::default()
                };
                let _ = client
                    .publish(
                        &topics.result,
                        QoS::AtLeastOnce,
                        false,
                        closing.encode_to_vec(),
                    )
                    .await;
                let _ = client.disconnect().await;
                // Every write is owned by the event loop. Returning here would
                // drop the queued route close and DISCONNECT unflushed, so the
                // documented HostRouteClose would never reach Access.
                drain_shutdown(&mut eventloop).await;
            }
            return Ok(());
        }
        tokio::time::sleep(Duration::from_secs(1)).await;
    }
}

/// Let the event loop write the queued closing publish and DISCONNECT. Bounded
/// so a dead broker cannot hold process shutdown open.
async fn drain_shutdown(eventloop: &mut rumqttc::v5::EventLoop) {
    let deadline = tokio::time::Instant::now() + Duration::from_secs(2);
    loop {
        match tokio::time::timeout_at(deadline, eventloop.poll()).await {
            Ok(Ok(Event::Outgoing(rumqttc::Outgoing::Disconnect))) => return,
            Ok(Ok(_)) => {}
            Ok(Err(_)) | Err(_) => return,
        }
    }
}

/// Bounded class for a rumqttc error. The raw error can name a broker or TLS
/// endpoint, which must never reach the log.
fn mqtt_error_class(error: &rumqttc::v5::ConnectionError) -> &'static str {
    use rumqttc::v5::ConnectionError as E;
    match error {
        E::MqttState(_) => "mqtt_state",
        E::Timeout(_) => "timeout",
        E::Io(_) => "io",
        E::ConnectionRefused(_) => "connection_refused",
        E::NotConnAck(_) => "not_connack",
        E::RequestsDone => "requests_done",
        _ => "other",
    }
}

fn host_ready(router: &HostRouter, closing: bool, connection_generation: u64) -> HostReady {
    let mut ready = HostReady {
        host_id: router.host_id().to_string(),
        connected_at_unix_ms: crate::util::now_unix_ms(),
        receive: Some(whalerein_proto::ReceiveAdvertisement {
            profile: whalerein_proto::TransportProfile::Default as i32,
            budget: Some(whalerein_proto::TransportBudget {
                packet_bytes: receive_packet_bytes(),
                envelope_bytes: whalerein_proto::default_transport_profile_values().envelope_bytes,
                bulk_concurrency: whalerein_proto::default_transport_profile_values()
                    .bulk_concurrency,
                reserved_bytes: whalerein_proto::default_transport_profile_values().reserved_bytes,
                transfer_timeout_ms: whalerein_proto::default_transport_profile_values()
                    .transfer_timeout_ms,
            }),
            connection_generation,
            relay_version: outgoing_epoch(),
        }),
        relay_version: outgoing_epoch(),
        route_closing: closing,
        display_name: std::env::var("WHALEREIN_HUB_DISPLAY_NAME").unwrap_or_default(),
        os_family: std::env::var("WHALEREIN_HUB_OS").unwrap_or_default(),
        ..Default::default()
    };
    router.sign_readiness(&mut ready);
    ready
}

#[cfg(test)]
mod tests {
    use super::*;
    use prost::bytes::BytesMut;
    use rumqttc::v5::mqttbytes::{v5::Packet, Error};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::{TcpListener, TcpStream};

    async fn read_packet(socket: &mut TcpStream, buffer: &mut BytesMut) -> Packet {
        tokio::time::timeout(Duration::from_secs(10), async {
            loop {
                match Packet::read(buffer, None) {
                    Ok(packet) => return packet,
                    Err(Error::InsufficientBytes(_)) => {
                        assert_ne!(socket.read_buf(buffer).await.unwrap(), 0);
                    }
                    Err(error) => panic!("fixture MQTT decode failed: {error}"),
                }
            }
        })
        .await
        .expect("fixture packet arrived")
    }

    async fn try_read_packet(socket: &mut TcpStream, buffer: &mut BytesMut) -> Option<Packet> {
        loop {
            // rumqttc writes this valid short DISCONNECT but its packet reader
            // rejects zero-length frames other than PING packets.
            if buffer.starts_with(&[0xe0, 0]) {
                use rumqttc::v5::mqttbytes::v5::{Disconnect, DisconnectReasonCode};
                let _ = buffer.split_to(2);
                return Some(Packet::Disconnect(Disconnect::new(
                    DisconnectReasonCode::NormalDisconnection,
                )));
            }
            match Packet::read(buffer, None) {
                Ok(packet) => return Some(packet),
                Err(Error::InsufficientBytes(_)) => match socket.read_buf(buffer).await {
                    Ok(0) | Err(_) => return None,
                    Ok(_) => {}
                },
                Err(_) => return None,
            }
        }
    }

    async fn write_packet(socket: &mut TcpStream, packet: Packet) {
        let mut bytes = BytesMut::new();
        packet.write(&mut bytes, None).unwrap();
        socket.write_all(&bytes).await.unwrap();
    }

    #[test]
    fn presence_only_accepts_a_connection_close_with_its_exact_scope() {
        let closed = PresenceEvent::closed_connection(
            br#"{"event":"connection_closed","device_id":"fixture","connection_ref":"0123:old"}"#,
        )
        .unwrap();
        assert_eq!(closed.device_id, "fixture");
        assert_eq!(closed.connection_ref, "0123:old");
        for other in [
            &br#"{"event":"request_stale","device_id":"fixture","connection_ref":"0123:old"}"#[..],
            &br#"{"event":"connection_closed","device_id":"fixture"}"#[..],
            &b"invalid"[..],
        ] {
            assert!(PresenceEvent::closed_connection(other).is_none());
        }
    }

    #[test]
    fn only_quota_acknowledgements_are_counted_as_publish_rejections() {
        use rumqttc::v5::mqttbytes::v5::{PubAck, PubAckReason, PubRec, PubRecReason};
        let ack = |reason| {
            Incoming::PubAck(PubAck {
                pkid: 1,
                reason,
                properties: None,
            })
        };
        let rec = |reason| {
            Incoming::PubRec(PubRec {
                pkid: 1,
                reason,
                properties: None,
            })
        };
        assert!(publish_refused_for_quota(&ack(PubAckReason::QuotaExceeded)));
        assert!(publish_refused_for_quota(&rec(PubRecReason::QuotaExceeded)));
        // Other reason codes keep their previous behavior: no counter, no
        // disconnect, and no credential handling here.
        for packet in [
            ack(PubAckReason::Success),
            ack(PubAckReason::NotAuthorized),
            ack(PubAckReason::UnspecifiedError),
            rec(PubRecReason::Success),
            rec(PubRecReason::NotAuthorized),
        ] {
            assert!(!publish_refused_for_quota(&packet));
        }
    }

    #[test]
    fn relay_tls_uses_the_hybrid_group_and_explicit_alpn() {
        let plain_tls = tls_with_ca(Vec::new());
        let configured_alpn = vec![b"mqtt".to_vec()];
        let relay_tls = tls_with_ca_alpn(Vec::new(), Some(configured_alpn.clone()));
        for (transport, expected_alpn) in [(plain_tls, vec![]), (relay_tls, configured_alpn)] {
            let Transport::Tls(rumqttc::TlsConfiguration::Rustls(config)) = transport else {
                panic!("expected rustls transport");
            };
            assert_eq!(config.alpn_protocols, expected_alpn);
            let groups = config.crypto_provider().kx_groups.as_slice();
            assert_eq!(groups.len(), 1);
            assert_eq!(groups[0].name(), rustls::NamedGroup::X25519MLKEM768);
        }
    }

    #[test]
    fn reply_expiry_respects_both_deadlines_and_keeps_correlation() {
        let broker_now = tokio::time::Instant::now();
        let app_now = crate::util::now_unix_ms();
        let properties = |expires_at_unix_ms, broker_deadline| {
            QueryReply {
                request_id: "fixture-query".into(),
                expires_at_unix_ms,
                broker_deadline,
            }
            .properties()
        };
        assert!(properties(app_now - 1, None).is_none());
        assert!(properties(app_now + 30_000, Some(broker_now)).is_none());

        let capped = properties(app_now + 30_000, Some(broker_now + Duration::from_secs(2)))
            .expect("broker deadline has time remaining");
        assert_eq!(
            capped.correlation_data.as_deref(),
            Some(&b"fixture-query"[..])
        );
        assert_eq!(capped.message_expiry_interval, Some(2));

        let app_only = properties(app_now + 10_000, None)
            .expect("application deadline works without a broker property");
        assert_eq!(app_only.correlation_data, capped.correlation_data);
        assert_eq!(app_only.message_expiry_interval, Some(10));
    }

    #[tokio::test]
    async fn mqtt_result_lane_sends_query_properties_and_plain_control_results() {
        use rumqttc::v5::mqttbytes::v5::{
            ConnAck, ConnectReturnCode, PubAck, PubAckReason, Publish, SubAck, SubscribeReasonCode,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::standalone("fixture").unwrap(),
            crate::ServiceMode::Standalone,
        )
        .unwrap();
        let router = Arc::new(HostRouter::new(
            hub,
            "host-1",
            super::super::crypto::HostIdentity::generate(),
        ));
        let (shutdown, receiver) = watch::channel(false);
        let config = MqttConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            client_id: "fixture-host".into(),
            username: String::new(),
            password: String::new(),
            keep_alive: Duration::from_secs(30),
            tls: None,
        };
        let transport = tokio::spawn(run(Arc::clone(&router), config, receiver));
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buffer = BytesMut::new();
        assert!(matches!(
            read_packet(&mut socket, &mut buffer).await,
            Packet::Connect(..)
        ));
        write_packet(
            &mut socket,
            Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }),
        )
        .await;
        let topics = Topics::new("host-1");
        loop {
            match read_packet(&mut socket, &mut buffer).await {
                Packet::Subscribe(subscription) => {
                    write_packet(
                        &mut socket,
                        Packet::SubAck(SubAck {
                            pkid: subscription.pkid,
                            return_codes: vec![
                                SubscribeReasonCode::Success(QoS::AtLeastOnce);
                                subscription.filters.len()
                            ],
                            properties: None,
                        }),
                    )
                    .await;
                }
                Packet::Publish(ready) => {
                    assert_eq!(ready.topic.as_ref(), topics.result.as_bytes());
                    let result = HostResult::decode(ready.payload).unwrap();
                    assert!(result.request_id.is_empty());
                    assert!(HostReady::decode(result.result_body.as_slice())
                        .unwrap()
                        .receive
                        .is_some());
                    write_packet(
                        &mut socket,
                        Packet::PubAck(PubAck {
                            pkid: ready.pkid,
                            reason: PubAckReason::QuotaExceeded,
                            properties: None,
                        }),
                    )
                    .await;
                    break;
                }
                packet => panic!("unexpected fixture packet: {packet:?}"),
            }
        }

        // The 0x97 PUBACK is counted as a distinct outcome and must not drop
        // the broker link or clear the Host credential.
        tokio::time::timeout(Duration::from_secs(5), async {
            while router.quota_rejected_publishes() != 1 {
                tokio::time::sleep(Duration::from_millis(10)).await;
            }
        })
        .await
        .expect("quota rejection counted");

        for (request_id, kind, deadline) in [
            ("expired-query", RequestKind::Query, -1),
            ("current-query", RequestKind::Query, 20_000),
            ("host-status", RequestKind::HostClients, 20_000),
        ] {
            let request = HostRequest {
                request_id: request_id.into(),
                host_id: "host-1".into(),
                device_id: "fixture-phone".into(),
                kind: kind as i32,
                expires_at_unix_ms: crate::util::now_unix_ms() + deadline,
                protocol_version: super::super::router::APPLICATION_PROTOCOL,
                relay_version: outgoing_epoch(),
                ..Default::default()
            };
            let properties = (kind == RequestKind::Query).then_some(PublishProperties {
                message_expiry_interval: Some(5),
                ..Default::default()
            });
            write_packet(
                &mut socket,
                Packet::Publish(Publish::new(
                    &topics.request,
                    QoS::AtMostOnce,
                    request.encode_to_vec(),
                    properties,
                )),
            )
            .await;
        }

        let mut query_observed = false;
        let mut control_observed = false;
        while !(query_observed && control_observed) {
            let Packet::Publish(reply) = read_packet(&mut socket, &mut buffer).await else {
                panic!("Host result publish");
            };
            assert_eq!(reply.topic.as_ref(), topics.result.as_bytes());
            write_packet(&mut socket, Packet::PubAck(PubAck::new(reply.pkid, None))).await;
            let result = HostResult::decode(reply.payload).unwrap();
            match result.request_id.as_str() {
                "current-query" => {
                    let properties = reply.properties.expect("query reply properties");
                    assert_eq!(
                        properties.correlation_data.as_deref(),
                        Some(&b"current-query"[..])
                    );
                    assert!((1..=5).contains(&properties.message_expiry_interval.unwrap()));
                    query_observed = true;
                }
                "host-status" => {
                    assert!(reply.properties.is_none());
                    assert_eq!(result.status, OnlineStatus::Succeeded as i32);
                    control_observed = true;
                }
                "" => (),
                other => panic!("unexpected reply scope: {other}"),
            }
        }
        assert_eq!(router.quota_rejected_publishes(), 1);
        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), transport)
            .await
            .expect("transport shutdown")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn transport_keeps_the_initial_connection_while_the_connack_is_delayed() {
        use rumqttc::v5::mqttbytes::v5::{ConnAck, ConnectReturnCode};

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::standalone("fixture").unwrap(),
            crate::ServiceMode::Standalone,
        )
        .unwrap();
        let router = Arc::new(HostRouter::new(
            hub,
            "host-1",
            super::super::crypto::HostIdentity::generate(),
        ));
        let (shutdown, receiver) = watch::channel(false);
        let config = MqttConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            client_id: "fixture-host".into(),
            username: String::new(),
            password: String::new(),
            keep_alive: Duration::from_secs(30),
            tls: None,
        };
        let transport = tokio::spawn(run(router, config, receiver));
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buffer = BytesMut::new();
        assert!(matches!(
            read_packet(&mut socket, &mut buffer).await,
            Packet::Connect(..)
        ));

        // Hold the ConnAck past the 1.5 s presence interval. The transport must
        // keep this connection alive and keep waiting for the ConnAck. A
        // select branch that completes while the event loop is still building
        // the connection cancels that future and aborts the TCP session.
        tokio::time::sleep(Duration::from_millis(1700)).await;
        write_packet(
            &mut socket,
            Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }),
        )
        .await;
        assert!(matches!(
            read_packet(&mut socket, &mut buffer).await,
            Packet::Subscribe(..)
        ));

        shutdown.send(true).unwrap();
        tokio::time::timeout(Duration::from_secs(10), transport)
            .await
            .expect("transport shutdown")
            .unwrap()
            .unwrap();
    }

    #[tokio::test]
    async fn graceful_shutdown_publishes_the_route_close_and_disconnects() {
        use rumqttc::v5::mqttbytes::v5::{
            ConnAck, ConnectReturnCode, PubAck, Publish, SubAck, SubscribeReasonCode,
        };

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path())).unwrap();
        hub.set_authority(
            crate::AuthorityId::standalone("fixture").unwrap(),
            crate::ServiceMode::Standalone,
        )
        .unwrap();
        let router = Arc::new(HostRouter::new(
            hub,
            "host-1",
            super::super::crypto::HostIdentity::generate(),
        ));
        let (shutdown, receiver) = watch::channel(false);
        let config = MqttConfig {
            host: "127.0.0.1".into(),
            port: listener.local_addr().unwrap().port(),
            client_id: "fixture-host".into(),
            username: String::new(),
            password: String::new(),
            keep_alive: Duration::from_secs(30),
            tls: None,
        };
        let transport = tokio::spawn(run(router, config, receiver));
        let (mut socket, _) = tokio::time::timeout(Duration::from_secs(10), listener.accept())
            .await
            .unwrap()
            .unwrap();
        let mut buffer = BytesMut::new();
        assert!(matches!(
            read_packet(&mut socket, &mut buffer).await,
            Packet::Connect(..)
        ));
        write_packet(
            &mut socket,
            Packet::ConnAck(ConnAck {
                session_present: false,
                code: ConnectReturnCode::Success,
                properties: None,
            }),
        )
        .await;

        // Finish the handshake: ack subscriptions until the HostReady publish.
        loop {
            match read_packet(&mut socket, &mut buffer).await {
                Packet::Subscribe(subscription) => {
                    write_packet(
                        &mut socket,
                        Packet::SubAck(SubAck {
                            pkid: subscription.pkid,
                            return_codes: vec![
                                SubscribeReasonCode::Success(QoS::AtLeastOnce);
                                subscription.filters.len()
                            ],
                            properties: None,
                        }),
                    )
                    .await;
                }
                Packet::Publish(ready) => {
                    write_packet(&mut socket, Packet::PubAck(PubAck::new(ready.pkid, None))).await;
                    break;
                }
                packet => panic!("unexpected handshake packet: {packet:?}"),
            }
        }

        // The acknowledgement of this probe confirms that the Host consumed the
        // earlier subscription and publish acknowledgements before shutdown.
        let mut probe = Publish::new(
            Topics::new("host-1").presence,
            QoS::AtLeastOnce,
            b"{}".as_slice(),
            None,
        );
        probe.pkid = 77;
        write_packet(&mut socket, Packet::Publish(probe)).await;
        let ack = read_packet(&mut socket, &mut buffer).await;
        assert!(matches!(ack, Packet::PubAck(ack) if ack.pkid == 77));
        shutdown.send(true).unwrap();

        // The documented graceful-shutdown contract publishes
        // HostReady{route_closing=true} and then closes the MQTT session.
        let mut closing = false;
        let mut disconnected = false;
        for _ in 0..8 {
            let Some(packet) = tokio::time::timeout(
                Duration::from_secs(3),
                try_read_packet(&mut socket, &mut buffer),
            )
            .await
            .ok()
            .flatten() else {
                break;
            };
            match packet {
                Packet::Publish(publish) => {
                    let result = HostResult::decode(publish.payload).unwrap();
                    if !result.request_id.is_empty() {
                        continue;
                    }
                    let ready = HostReady::decode(result.result_body.as_slice()).unwrap();
                    if ready.route_closing {
                        closing = true;
                    }
                }
                Packet::Disconnect(..) => {
                    disconnected = true;
                    break;
                }
                _ => {}
            }
        }
        assert!(closing, "graceful shutdown did not publish route_closing");
        assert!(disconnected, "graceful shutdown did not send DISCONNECT");
        tokio::time::timeout(Duration::from_secs(10), transport)
            .await
            .expect("transport shutdown")
            .unwrap()
            .unwrap();
    }

    #[test]
    fn readiness_coalesces_count_changes_and_refreshes_unchanged_counts() {
        assert!(!summary_due(Duration::from_millis(900), true));
        assert!(summary_due(Duration::from_millis(1500), true));
        assert!(!summary_due(Duration::from_millis(1500), false));
        assert!(!summary_due(Duration::from_secs(29), false));
        assert!(summary_due(Duration::from_secs(30), false));
    }

    #[test]
    fn topics_are_host_scoped() {
        let topics = topics("host-1");
        assert_eq!(topics.request, "whalerein/v1/h/host-1/request");
        assert_eq!(topics.result, "whalerein/v1/h/host-1/result");
        assert_eq!(
            topics.self_status_request,
            "whalerein/v1/h/host-1/svc/self-status/request"
        );
        let config = MqttConfig {
            host: "h".into(),
            port: 1,
            client_id: "c".into(),
            username: "u".into(),
            password: "secret".into(),
            keep_alive: Duration::from_secs(5),
            tls: None,
        };
        let debug = format!("{config:?}");
        assert!(!debug.contains("secret"));
        assert!(debug.contains("tls"));
    }
}

#[cfg(test)]
mod retry_tests {
    use super::*;
    use std::sync::Arc;

    #[test]
    fn request_concurrency_defaults_to_eight_and_rejects_zero() {
        assert_eq!(super::parse_request_concurrency(None), 8);
        assert_eq!(super::parse_request_concurrency(Some("3")), 3);
        assert_eq!(super::parse_request_concurrency(Some("0")), 8);
        assert_eq!(super::parse_request_concurrency(Some("not-a-number")), 8);
    }

    #[tokio::test]
    async fn a_slow_upload_does_not_block_another_request() {
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(8));
        let slow = tokio::spawn(super::run_with_permit(
            std::sync::Arc::clone(&permits),
            async {
                tokio::time::sleep(Duration::from_millis(300)).await;
                "upload"
            },
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let fast = tokio::spawn(super::run_with_permit(
            std::sync::Arc::clone(&permits),
            async { "keepalive" },
        ));
        let fast = tokio::time::timeout(Duration::from_millis(100), fast)
            .await
            .expect("a second request must be serviced while the upload runs")
            .unwrap();
        assert_eq!(fast, "keepalive");
        assert_eq!(slow.await.unwrap(), "upload");
    }

    #[tokio::test]
    async fn the_request_semaphore_bounds_concurrency() {
        let permits = std::sync::Arc::new(tokio::sync::Semaphore::new(1));
        let first = tokio::spawn(super::run_with_permit(
            std::sync::Arc::clone(&permits),
            async {
                tokio::time::sleep(Duration::from_millis(200)).await;
                1
            },
        ));
        tokio::time::sleep(Duration::from_millis(20)).await;
        let second = tokio::spawn(super::run_with_permit(
            std::sync::Arc::clone(&permits),
            async { 2 },
        ));
        tokio::time::sleep(Duration::from_millis(50)).await;
        assert!(
            !second.is_finished(),
            "the second task waits for the permit"
        );
        assert_eq!(first.await.unwrap(), 1);
        assert_eq!(second.await.unwrap(), 2);
    }

    #[tokio::test]
    async fn an_unreachable_broker_retries_until_shutdown() {
        let dir = tempfile::tempdir().unwrap();
        let hub = crate::Hub::open(crate::HubConfig::new(dir.path().join("hub"))).unwrap();
        hub.set_authority(
            crate::AuthorityId::cloud("a", "w").unwrap(),
            crate::ServiceMode::Cloud,
        )
        .unwrap();
        let router = HostRouter::new(
            Arc::clone(&hub),
            "host-1",
            crate::transport::crypto::HostIdentity::generate(),
        );
        let generation = crate::transport::router::next_receive_generation();
        assert_eq!(
            host_ready(&router, true, generation)
                .receive
                .expect("receive advertisement")
                .connection_generation,
            generation
        );
        assert!(host_ready(&router, true, generation).route_closing);
        assert!(!host_ready(&router, false, generation).route_closing);
        let (sender, receiver) = watch::channel(false);
        let config = MqttConfig {
            host: "127.0.0.1".into(),
            port: 1,
            client_id: "c".into(),
            username: String::new(),
            password: String::new(),
            keep_alive: Duration::from_secs(5),
            tls: None,
        };
        let task = tokio::spawn(run(Arc::new(router), config, receiver));
        tokio::time::sleep(Duration::from_millis(150)).await;
        let _ = sender.send(true);
        let result = tokio::time::timeout(Duration::from_secs(5), task).await;
        assert!(result.is_ok());
    }

    #[test]
    fn live_outbound_uses_the_device_live_topic_and_qos_zero() {
        let envelope = whalerein_proto::EventEnvelope::default();
        let (topic, qos, _) = outbound_message(
            super::super::router::Outbound::Live {
                device_id: "d1".into(),
                envelope: envelope.clone(),
                #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
                preview: None,
            },
            "h1",
            "whalerein/v1/h/h1/event",
        );
        assert_eq!(topic, "whalerein/v1/h/h1/d/d1/live");
        assert_eq!(qos, QoS::AtMostOnce);
        let (topic, qos, _) = outbound_message(
            super::super::router::Outbound::Event {
                device_id: "d1".into(),
                envelope,
            },
            "h1",
            "whalerein/v1/h/h1/event",
        );
        assert_eq!(topic, "whalerein/v1/h/h1/event");
        assert_eq!(qos, QoS::AtLeastOnce);
    }
}
