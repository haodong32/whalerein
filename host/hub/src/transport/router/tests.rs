//! In-process transport tests: a device performs the Noise handshake and
//! exchanges encrypted frames with the Host router.

use super::{history_change, source_capabilities};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::Arc;
use std::time::Duration;
use tokio::io::{AsyncReadExt, AsyncWriteExt};

use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};
use prost::Message as _;
use whalerein_crypto::{decode_nonce, encode_nonce};
use whalerein_crypto::{
    AuthenticatedResponder, EphemeralSeed, HybridIdentity, IdentitySeed, Initiator,
    HYBRID_PUBLIC_KEY_LEN,
};
use whalerein_proto::{
    request_payload, response_payload, ChannelHello, EncryptedFrame, ErrorCode, HostRequest,
    HostResult, ListSessions, Ping, RequestKind, RequestPayload, ResponsePayload,
};

use super::{
    hub_error, HostRouter, OverflowSignal, APPLICATION_PROTOCOL, RELAY_VERSION, ROUTING_VERSION,
};
use crate::synthetic::SyntheticAdapter;
use crate::transport::crypto::{
    channel_prologue, request_aad, ChannelKeys, HostIdentity, RequestAad,
};
use crate::{AuthorityId, DeviceId, Hub, HubConfig, Rights, ServiceMode};

mod alerts;
mod attachments;
mod authority_handshake;
mod catalog;
mod direct_path;
mod kind_boundary;
mod pairing;
mod picker;
mod revocations;
mod watch;

const PHONE: &str = "phone";

fn take_envelope(outbound: super::Outbound) -> whalerein_proto::EventEnvelope {
    match outbound {
        super::Outbound::Event { envelope, .. } | super::Outbound::Live { envelope, .. } => {
            envelope
        }
        super::Outbound::SessionAlert { .. } => panic!("session alerts carry no event envelope"),
    }
}

#[path = "../../../../../tests/fixtures/http.rs"]
mod http;
use http::{find_bytes, read_http_request};

fn request_body_bytes(request: &[u8]) -> &[u8] {
    let body_start = find_bytes(request, b"\r\n\r\n").expect("request headers") + 4;
    &request[body_start..]
}

struct FixtureHandshake {
    identity: HybridIdentity,
    prologue: String,
    initiator: Option<Initiator>,
    peer: Option<AuthenticatedResponder>,
    keys: Option<ChannelKeys>,
}

impl FixtureHandshake {
    fn write_message(
        &mut self,
        payload: &[u8],
        output: &mut [u8],
    ) -> Result<usize, whalerein_crypto::CryptoError> {
        let message = if let Some(peer) = self.peer.take() {
            let fingerprint = peer.peer().fingerprint();
            let (session, message) = peer.finish(&fingerprint, &self.identity, payload)?;
            self.keys = Some(session.keys);
            message
        } else {
            let (initiator, message) =
                Initiator::start(&self.prologue, payload, &EphemeralSeed::generate()?)?;
            self.initiator = Some(initiator);
            message
        };
        let target = output
            .get_mut(..message.len())
            .ok_or(whalerein_crypto::CryptoError::InvalidHandshake)?;
        target.copy_from_slice(&message);
        Ok(message.len())
    }

    fn read_message(
        &mut self,
        message: &[u8],
        output: &mut [u8],
    ) -> Result<usize, whalerein_crypto::CryptoError> {
        let peer = self
            .initiator
            .take()
            .ok_or(whalerein_crypto::CryptoError::InvalidHandshake)?
            .receive(message)?;
        let len = peer.payload().len();
        let target = output
            .get_mut(..len)
            .ok_or(whalerein_crypto::CryptoError::InvalidHandshake)?;
        target.copy_from_slice(peer.payload());
        self.peer = Some(peer);
        Ok(len)
    }

    /// Transcript hash after Msg 1 and Msg 2, the value a managed session's
    /// `SessionProof` signs over. Available once the initiator consumed Msg 2.
    fn pre_finish_transcript_hash(&self) -> [u8; 32] {
        self.peer
            .as_ref()
            .expect("the initiator consumed Msg 2")
            .pre_finish_transcript_hash()
    }
}

struct Device {
    id: String,
    private: [u8; 32],
    public: [u8; HYBRID_PUBLIC_KEY_LEN],
    channel_id: String,
    handshake: FixtureHandshake,
    grant_id: String,
    keys: Option<ChannelKeys>,
    send: u64,
    ready: Option<whalerein_proto::ChannelReady>,
    /// Whether this fixture client advertises `ChannelHello.catalog_changed_events`.
    catalog_changed_events: bool,
    /// Serialized Cloud-signed `ScopedAuthority` this client puts in
    /// `ChannelHello.scoped_authority`. Empty keeps standalone/legacy behavior.
    scoped_authority: Vec<u8>,
    /// Grant generation Access stamps on requests for this device.
    grant_generation: u64,
}

impl Device {
    fn new() -> Self {
        let mut private = [0u8; 32];
        crate::util::fill_random(&mut private);
        let public = *IdentitySeed::try_from(private.as_slice())
            .unwrap()
            .signing_identity()
            .public_key()
            .as_bytes();
        Self {
            id: PHONE.into(),
            private,
            public,
            channel_id: "channel-1".into(),
            handshake: Self::state(&private, "unused"),
            keys: None,
            send: 0,
            ready: None,
            grant_id: String::new(),
            catalog_changed_events: false,
            scoped_authority: Vec::new(),
            grant_generation: 0,
        }
    }

    fn state(seed: &[u8; 32], prologue: &str) -> FixtureHandshake {
        FixtureHandshake {
            identity: IdentitySeed::try_from(seed.as_slice())
                .unwrap()
                .signing_identity(),
            prologue: prologue.to_owned(),
            initiator: None,
            peer: None,
            keys: None,
        }
    }

    fn begin(&mut self, host_id: &str) {
        let prologue = channel_prologue(host_id, &self.id, &self.channel_id);
        self.handshake = Self::state(&self.private, &prologue);
    }

    fn hello(&mut self, host_id: &str, routing_version: u32) -> Vec<u8> {
        let hello = ChannelHello {
            device_id: self.id.clone(),
            host_id: host_id.into(),
            protocol_version: APPLICATION_PROTOCOL,
            capabilities: None,
            client_nonce: "n".into(),
            receive: None,
            routing_version,
            grant_id: self.grant_id.clone(),
            catalog_changed_events: self.catalog_changed_events,
            scoped_authority: self.scoped_authority.clone(),
        };
        let mut message = vec![0u8; 12288];
        let len = self
            .handshake
            .write_message(&hello.encode_to_vec(), &mut message)
            .unwrap();
        message.truncate(len);
        message
    }

    fn finish(&mut self, message: &[u8]) {
        let mut payload = vec![0u8; 12288];
        let len = self.handshake.read_message(message, &mut payload).unwrap();
        let ready = whalerein_proto::ChannelReady::decode(&payload[..len]).unwrap();
        assert_eq!(ready.host_id, "host-1");
        assert_eq!(ready.routing_version, ROUTING_VERSION);
        self.ready = Some(ready);
    }

    fn complete(&mut self) {
        self.keys = self.handshake.keys.take();
    }

    fn seal(&mut self, aad: &[u8], payload: &RequestPayload) -> EncryptedFrame {
        let keys = self.keys.as_ref().unwrap();
        let key = keys.split_for_test().0;
        let nonce = encode_nonce(self.send);
        self.send += 1;
        let cipher = ChaCha20Poly1305::new_from_slice(&key).unwrap();
        let ciphertext = cipher
            .encrypt(
                Nonce::from_slice(&nonce),
                Payload {
                    msg: &payload.encode_to_vec(),
                    aad,
                },
            )
            .unwrap();
        EncryptedFrame {
            channel_id: self.channel_id.clone(),
            nonce: nonce.to_vec(),
            ciphertext,
        }
    }

    fn open(&self, frame: &EncryptedFrame, aad: &[u8]) -> ResponsePayload {
        let keys = self.keys.as_ref().unwrap();
        assert_eq!(frame.nonce.len(), 12);
        let _ = decode_nonce(&frame.nonce).unwrap();
        let cipher = ChaCha20Poly1305::new_from_slice(&keys.split_for_test().1).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&frame.nonce),
                Payload {
                    msg: &frame.ciphertext,
                    aad,
                },
            )
            .unwrap();
        ResponsePayload::decode(plaintext.as_slice()).unwrap()
    }
}

// Access redelivers a request until its reply is acknowledged, so the Host can
// observe the same HELLO twice. The duplicate must restart the pending
// handshake instead of being decoded as a malformed FINISH.
#[tokio::test]
async fn a_retransmitted_hello_restarts_the_pending_handshake() {
    let (_hub, router, mut device) = fixture().await;
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let first = router
        .handle(request(
            "r1",
            RequestKind::Handshake,
            &device,
            hello.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{first:?}"
    );
    let replay = router
        .handle(request("r2", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        replay.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{replay:?}"
    );
    // The restarted handshake completes against the replay reply.
    device.finish(&replay.result_body);
    let finish = {
        let mut message = vec![0u8; 12288];
        let len = device.handshake.write_message(&[], &mut message).unwrap();
        message.truncate(len);
        message
    };
    device.complete();
    let done = router
        .handle(request("r3", RequestKind::Handshake, &device, finish))
        .await
        .unwrap();
    assert_eq!(
        done.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{done:?}"
    );
}

#[tokio::test]
async fn offline_presence_fences_a_pending_device_handshake() {
    let (_hub, router, mut device) = fixture().await;
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let opening = router
        .handle(request(
            "offline-open",
            RequestKind::Handshake,
            &device,
            hello,
        ))
        .await
        .unwrap();
    assert_eq!(
        opening.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{opening:?}"
    );

    router.release_device(&device.id);

    device.finish(&opening.result_body);
    let finish = {
        let mut message = vec![0u8; 12288];
        let len = device.handshake.write_message(&[], &mut message).unwrap();
        message.truncate(len);
        message
    };
    device.complete();
    let done = router
        .handle(request(
            "offline-finish",
            RequestKind::Handshake,
            &device,
            finish,
        ))
        .await
        .unwrap();
    assert_eq!(
        done.status,
        whalerein_proto::OnlineStatus::Rejected as i32,
        "{done:?}"
    );
    assert_eq!(
        done.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    assert_eq!(router.channel_registry.connected_client_count(), 0);

    // A fresh handshake after the Device reconnects is still accepted.
    establish(&router, &mut device).await;
    assert_eq!(router.channel_registry.connected_client_count(), 1);
}

fn request(id: &str, kind: RequestKind, device: &Device, body: Vec<u8>) -> HostRequest {
    HostRequest {
        request_id: id.into(),
        host_id: "host-1".into(),
        device_id: device.id.clone(),
        kind: kind as i32,
        command_id: String::new(),
        payload_digest: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        trace_id: String::new(),
        protocol_version: APPLICATION_PROTOCOL,
        channel_id: device.channel_id.clone(),
        body,
        transport: None,
        relay_version: RELAY_VERSION,
        body_reference: None,
        connection_ref: String::new(),
        grant_generation: device.grant_generation,
        enrollment_generation: 0,
        device_session_id: String::new(),
        proof_expected: false,
    }
}

async fn fixture() -> (Arc<Hub>, HostRouter, Device) {
    fixture_with_limits(crate::IsolationConfig::default()).await
}

async fn fixture_with_limits(limits: crate::IsolationConfig) -> (Arc<Hub>, HostRouter, Device) {
    let (hub, router, device, _receiver) = fixture_with_outbox_limits(limits).await;
    (hub, router, device)
}

async fn fixture_with_outbox() -> (
    Arc<Hub>,
    HostRouter,
    Device,
    tokio::sync::mpsc::Receiver<super::Outbound>,
) {
    fixture_with_outbox_limits(crate::IsolationConfig::default()).await
}

async fn fixture_with_outbox_limits(
    limits: crate::IsolationConfig,
) -> (
    Arc<Hub>,
    HostRouter,
    Device,
    tokio::sync::mpsc::Receiver<super::Outbound>,
) {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open_with_limits(HubConfig::new(dir.path().join("hub")), limits).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let mut device = Device::new();
    let grant = hub
        .admit_cloud_device(
            &DeviceId::parse(PHONE).unwrap(),
            crate::PublicKeyRef::from_public_key(&device.public),
            Rights::FULL,
        )
        .unwrap();
    hub.register_transport_peer(
        &DeviceId::parse(PHONE).unwrap(),
        &device.public,
        &grant.grant_id,
    )
    .unwrap();
    device.grant_id.clone_from(&grant.grant_id);
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, receiver) = tokio::sync::mpsc::channel(512);
    router.set_outbox(outbox, Arc::new(OverflowSignal::new()));
    // Keep the temp dir alive for the duration of the test.
    std::mem::forget(dir);
    (hub, router, device, receiver)
}

async fn establish(router: &HostRouter, device: &mut Device) {
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let first = router
        .handle(request("r1", RequestKind::Handshake, device, hello))
        .await
        .unwrap();
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    device.finish(&first.result_body);
    let finish = {
        let mut message = vec![0u8; 12288];
        let len = device.handshake.write_message(&[], &mut message).unwrap();
        message.truncate(len);
        message
    };
    device.complete();
    let second = router
        .handle(request("r2", RequestKind::Handshake, device, finish))
        .await
        .unwrap();
    assert_eq!(
        second.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{second:?}"
    );
}

/// Serialize one Msg 3 application payload. `None` produces an empty
/// `ChannelFinish` (zero bytes), which is exactly the pre-existing empty Msg 3
/// payload a standalone/legacy session sends.
fn channel_finish_payload(proof: Option<&whalerein_proto::SessionProof>) -> Vec<u8> {
    whalerein_proto::ChannelFinish {
        session_proof: proof.map(|proof| proof.encode_to_vec()).unwrap_or_default(),
    }
    .encode_to_vec()
}

/// Sign one `SessionProof` over the canonical Core/Access text with the
/// App-session proof key.
#[allow(clippy::too_many_arguments)]
fn session_proof(
    signing: &ed25519_dalek::SigningKey,
    session: &str,
    host: &str,
    device: &str,
    channel: &str,
    transcript_hash: &[u8; 32],
    issued_at_unix_ms: i64,
    expires_at_unix_ms: i64,
) -> whalerein_proto::SessionProof {
    use ed25519_dalek::Signer as _;
    let mut proof = whalerein_proto::SessionProof {
        session_id: session.into(),
        host_id: host.into(),
        device_id: device.into(),
        channel_id: channel.into(),
        transcript_hash: transcript_hash.to_vec(),
        issued_at_unix_ms,
        expires_at_unix_ms,
        signature: Vec::new(),
    };
    let canonical = super::session_proof_canonical(
        &proof.session_id,
        &proof.host_id,
        &proof.device_id,
        &proof.channel_id,
        transcript_hash,
        issued_at_unix_ms,
        expires_at_unix_ms,
    );
    proof.signature = signing.sign(canonical.as_bytes()).to_bytes().to_vec();
    proof
}

/// Drive SIGMA-I Msg 1 with `authority` in `ChannelHello.scoped_authority` and
/// assert the Host accepted it. The returned hash is the pre-finish transcript
/// hash the Msg 3 proof must sign.
async fn managed_hello(
    router: &HostRouter,
    device: &mut Device,
    authority: &whalerein_proto::ScopedAuthority,
) -> [u8; 32] {
    device.begin(router.host_id());
    device.scoped_authority = authority.encode_to_vec();
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let first = router
        .handle(request("r1", RequestKind::Handshake, device, hello))
        .await
        .unwrap();
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{first:?}"
    );
    device.finish(&first.result_body);
    device.handshake.pre_finish_transcript_hash()
}

/// Seal `payload` as Msg 3 and hand it to the Host.
async fn finish_channel(router: &HostRouter, device: &mut Device, payload: &[u8]) -> HostResult {
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(payload, &mut message)
        .unwrap();
    message.truncate(len);
    device.complete();
    router
        .handle(request("r2", RequestKind::Handshake, device, message))
        .await
        .unwrap()
}

/// Complete a managed channel exactly as Core does: authority in Msg 1, then a
/// correctly signed `SessionProof` in `ChannelFinish` as Msg 3.
async fn establish_managed(
    router: &HostRouter,
    device: &mut Device,
    authority: &whalerein_proto::ScopedAuthority,
    proof_key: &ed25519_dalek::SigningKey,
) {
    let hash = managed_hello(router, device, authority).await;
    let now = crate::util::now_unix_ms();
    let proof = session_proof(
        proof_key,
        &authority.session_id,
        router.host_id(),
        &device.id,
        &device.channel_id,
        &hash,
        now,
        now + 30_000,
    );
    let payload = channel_finish_payload(Some(&proof));
    let result = finish_channel(router, device, &payload).await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
}

fn aad(device: &Device, id: &str, expires: i64) -> Vec<u8> {
    aad_with_command(device, id, "", expires)
}

fn aad_with_command(device: &Device, id: &str, command_id: &str, expires: i64) -> Vec<u8> {
    aad_for_kind(device, RequestKind::Query, id, command_id, expires)
}

fn aad_for_kind(
    device: &Device,
    kind: RequestKind,
    id: &str,
    command_id: &str,
    expires: i64,
) -> Vec<u8> {
    request_aad(&RequestAad {
        request_id: id,
        host_id: "host-1",
        device_id: &device.id,
        kind,
        command_id,
        expires_at_unix_ms: expires,
    })
}

/// Whether a fixture payload belongs on the durable COMMAND lane.
///
/// This is the independent test view of the protocol split Core's
/// `Commands::control` uses. The shared `query`/`query_host` helpers predate
/// SEC-2's payload/kind enforcement and were used for both reads and controls;
/// they now seal each payload on its protocol-correct lane. Tests that
/// deliberately offer a payload on the wrong lane (for example SEC-2's
/// `kind_boundary` suite) build the mismatched frame directly instead.
fn fixture_payload_needs_command_lane(payload: &RequestPayload) -> bool {
    matches!(
        payload.payload.as_ref(),
        Some(
            request_payload::Payload::SendMessage(_)
                | request_payload::Payload::Interrupt(_)
                | request_payload::Payload::ResolveApproval(_)
                | request_payload::Payload::SelectSessionModel(_)
                | request_payload::Payload::CreateSession(_)
                | request_payload::Payload::UpdatePendingQueue(_)
                | request_payload::Payload::AnswerQuestion(_)
                | request_payload::Payload::CancelQuestion(_)
                | request_payload::Payload::ForkSession(_)
        )
    )
}

#[tokio::test]
async fn handshake_and_ping_round_trip() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    assert_eq!(router.fingerprint().len(), 64);
    let payload = RequestPayload {
        payload: Some(whalerein_proto::request_payload::Payload::Ping(Ping {
            client_time_unix_ms: 1,
        })),
    };
    let expires = crate::util::now_unix_ms() + 30_000;
    let frame = device.seal(&aad(&device, "q1", expires), &payload);
    let mut query = request("q1", RequestKind::Query, &device, frame.encode_to_vec());
    query.expires_at_unix_ms = expires;
    let result = router.handle(query).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let frame = EncryptedFrame::decode(result.result_body.as_slice()).unwrap();
    let response = device.open(&frame, &aad(&device, "q1", expires));
    assert!(matches!(
        response.payload,
        Some(response_payload::Payload::Pong(_))
    ));
}

#[tokio::test]
async fn routing_version_zero_is_rejected_before_a_channel_exists() {
    let (_hub, router, mut device) = fixture().await;
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), 0);
    let result = router
        .handle(request("r3", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::ProtocolVersionIncompatible as i32
    );
}

#[tokio::test]
async fn a_device_without_a_transport_key_cannot_handshake() {
    let (_hub, router, _device) = fixture().await;
    let mut stranger = Device::new();
    stranger.id = "stranger".into();
    stranger.begin(router.host_id());
    let hello = stranger.hello(router.host_id(), ROUTING_VERSION);
    let result = router
        .handle(request("r4", RequestKind::Handshake, &stranger, hello))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn a_replaced_device_key_fails_at_handshake_finish() {
    let (_hub, router, device) = fixture().await;
    let mut impostor = Device::new();
    impostor.id = PHONE.into();
    impostor.grant_id = device.grant_id;
    impostor.begin(router.host_id());
    let hello = impostor.hello(router.host_id(), ROUTING_VERSION);
    let first = router
        .handle(request("r5", RequestKind::Handshake, &impostor, hello))
        .await
        .unwrap();
    let mut message = vec![0u8; 12288];
    let len = impostor
        .handshake
        .read_message(&first.result_body, &mut message)
        .unwrap();
    assert!(len > 0);
    let mut finish = vec![0u8; 12288];
    let len = impostor.handshake.write_message(&[], &mut finish).unwrap();
    let result = router
        .handle(request(
            "r6",
            RequestKind::Handshake,
            &impostor,
            finish[..len].to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

async fn attach_shared(hub: &Hub, registration: &str) -> Arc<SyntheticAdapter> {
    attach_spec(hub, shared_spec(registration)).await
}

fn shared_spec(registration: &str) -> crate::synthetic::SyntheticInstanceSpec {
    crate::synthetic::SyntheticInstanceSpec::new(
        registration,
        registration,
        registration,
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_create()
    .with_models()
    .with_session(crate::synthetic::session(
        "native-1",
        "Session one",
        true,
        true,
        None,
    ))
}

async fn attach_spec(
    hub: &Hub,
    spec: crate::synthetic::SyntheticInstanceSpec,
) -> Arc<SyntheticAdapter> {
    let registration = spec.registration.clone();
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![spec]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate(&registration).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    adapter
}

/// Send one encrypted payload and return the Host result. Reads travel on the
/// QUERY lane; control payloads travel on the durable COMMAND lane with the
/// request id as the operation id, matching what Core's `Commands::control`
/// sends. Deliberate lane-mismatch tests bypass this helper.
async fn query_host(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    payload: RequestPayload,
) -> HostResult {
    let expires = crate::util::now_unix_ms() + 30_000;
    if fixture_payload_needs_command_lane(&payload) {
        let aad = aad_for_kind(device, RequestKind::Command, id, id, expires);
        let frame = device.seal(&aad, &payload);
        let mut request = request(id, RequestKind::Command, device, frame.encode_to_vec());
        request.command_id = id.to_string();
        request.expires_at_unix_ms = expires;
        return router.handle(request).await.unwrap();
    }
    let aad = aad(device, id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(id, RequestKind::Query, device, frame.encode_to_vec());
    request.expires_at_unix_ms = expires;
    router.handle(request).await.unwrap()
}

/// Send one durable COMMAND request (`RequestKind::Command`) with an explicit
/// operation id, matching what Access forwards for a Device command.
async fn command_host_with_id(
    router: &HostRouter,
    device: &mut Device,
    request_id: &str,
    command_id: &str,
    payload: RequestPayload,
) -> HostResult {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_for_kind(
        device,
        RequestKind::Command,
        request_id,
        command_id,
        expires,
    );
    let frame = device.seal(&aad, &payload);
    let mut request = request(
        request_id,
        RequestKind::Command,
        device,
        frame.encode_to_vec(),
    );
    request.command_id = command_id.to_string();
    request.expires_at_unix_ms = expires;
    router.handle(request).await.unwrap()
}

fn send_command_payload(session: &str) -> RequestPayload {
    RequestPayload {
        payload: Some(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: session.to_string(),
                text: "hello".into(),
                delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                ..Default::default()
            },
        )),
    }
}

/// Send one control payload over the durable COMMAND lane with an explicit
/// operation id and return the decrypted response. Used by command tests that
/// need to inspect the domain payload rather than only the Host result.
async fn command_reply(
    router: &HostRouter,
    device: &mut Device,
    request_id: &str,
    command_id: &str,
    payload: RequestPayload,
) -> ResponsePayload {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad_for_kind(
        device,
        RequestKind::Command,
        request_id,
        command_id,
        expires,
    );
    let frame = device.seal(&aad, &payload);
    let mut request = request(
        request_id,
        RequestKind::Command,
        device,
        frame.encode_to_vec(),
    );
    request.command_id = command_id.to_string();
    request.expires_at_unix_ms = expires;
    let result = router.handle(request).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let frame = EncryptedFrame::decode(result.result_body.as_slice()).unwrap();
    device.open(&frame, &aad)
}

async fn command_result_view(
    router: &HostRouter,
    device: &mut Device,
    request_id: &str,
    command_id: &str,
) -> whalerein_proto::CommandResult {
    let response = query(
        router,
        device,
        request_id,
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: command_id.to_string(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = response.payload else {
        panic!("expected CommandResult, got {response:?}");
    };
    result
}

async fn query(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    payload: RequestPayload,
) -> ResponsePayload {
    let expires = crate::util::now_unix_ms() + 30_000;
    let command_lane = fixture_payload_needs_command_lane(&payload);
    let (kind, command_id) = if command_lane {
        (RequestKind::Command, id)
    } else {
        (RequestKind::Query, "")
    };
    let aad = aad_for_kind(device, kind, id, command_id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(id, kind, device, frame.encode_to_vec());
    if command_lane {
        request.command_id = command_id.to_string();
    }
    request.expires_at_unix_ms = expires;
    let result = router.handle(request).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let frame = EncryptedFrame::decode(result.result_body.as_slice()).unwrap();
    device.open(&frame, &aad)
}

async fn only_session(router: &HostRouter, device: &mut Device) -> String {
    let list = query(
        router,
        device,
        "q-watch-sessions",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(list) = list.payload.unwrap() else {
        panic!("sessions");
    };
    list.sessions[0].session_id.clone()
}

async fn open_watch(router: &HostRouter, device: &mut Device, id: &str, session: &str) -> String {
    let ready = query(
        router,
        device,
        id,
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.to_string(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    ready.watch_id
}

async fn close_watch(router: &HostRouter, device: &mut Device, id: &str, watch_id: &str) {
    query(
        router,
        device,
        id,
        RequestPayload {
            payload: Some(request_payload::Payload::UnwatchSession(
                whalerein_proto::UnwatchSession {
                    watch_id: watch_id.to_string(),
                },
            )),
        },
    )
    .await;
}

async fn apply_revocation(
    router: &HostRouter,
    device: &Device,
    replay_id: &str,
    device_ids: &[&str],
    final_notice: bool,
    generations: &[(&str, u64)],
) -> HostResult {
    let notice = whalerein_proto::RevocationNotice {
        replay_id: replay_id.to_string(),
        device_ids: device_ids.iter().map(|id| id.to_string()).collect(),
        r#final: final_notice,
        revoked_at_unix_ms: 1,
        grant_generations: generations
            .iter()
            .map(|(id, generation)| (id.to_string(), *generation))
            .collect(),
    };
    router
        .handle(request(
            "rev-test",
            RequestKind::Revocation,
            device,
            notice.encode_to_vec(),
        ))
        .await
        .unwrap()
}

async fn replay_final_revocation(router: &HostRouter, device: &Device) {
    let result = apply_revocation(router, device, "rev-final", &[], true, &[]).await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "the final replay is acknowledged"
    );
    assert!(
        !router.revocations_pending(),
        "the final replay opens the revocation gate"
    );
}

fn scoped_authority(
    session: &str,
    device: &str,
    expires_at_unix_ms: i64,
) -> whalerein_proto::ScopedAuthority {
    whalerein_proto::ScopedAuthority {
        session_id: session.into(),
        device_id: device.into(),
        issued_at_unix_ms: 0,
        expires_at_unix_ms,
        ..Default::default()
    }
}

/// Complete the Noise exchange and return the Host's FINISH response.
async fn exchange_standalone(
    router: &HostRouter,
    device: &mut Device,
    claim_id: &str,
    token_hash: &str,
) -> (whalerein_proto::PairingClaim, HostResult) {
    exchange_standalone_with_window(
        router,
        device,
        claim_id,
        token_hash,
        Some(token_hash.to_string()),
    )
    .await
}

/// Drive HELLO and FINISH while the local Pairing window holds `window_token`.
///
/// `None` models a closed window: the Host must fence the FINISH instead of
/// staging an approval nobody is looking at.
async fn exchange_standalone_with_window(
    router: &HostRouter,
    device: &mut Device,
    claim_id: &str,
    token_hash: &str,
    window_token: Option<String>,
) -> (whalerein_proto::PairingClaim, HostResult) {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingHelloReply,
        PairingPhase,
    };

    let prior_requests = router
        .owner_snapshot(Default::default())
        .pairing_requests
        .len();
    let prologue = crate::transport::crypto::pairing_prologue("host-1", token_hash, claim_id);
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: device.id.clone(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let mut claim = PairingClaim {
        claim_id: claim_id.into(),
        token_hash: token_hash.into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: device.id.clone(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            &format!("{claim_id}-hello"),
            RequestKind::PairingClaim,
            device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert_eq!(
        router
            .owner_snapshot(Default::default())
            .pairing_requests
            .len(),
        prior_requests,
        "HELLO never creates an owner approval prompt",
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    let len = device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let ready = PairingHelloReply::decode(&payload[..len]).unwrap();
    assert_eq!(ready.host_id, "host-1");

    let auth_hash = vec![1u8; 32];
    let finish = PairingFinish {
        device_id: device.id.clone(),
        host_id: "host-1".into(),
        host_fingerprint: reply.host_fingerprint.clone(),
        device_auth_hash: auth_hash.clone(),
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    claim.phase = PairingPhase::Finish as i32;
    claim.handshake_message = message[..len].to_vec();
    claim.device_auth_hash = auth_hash.clone();
    router.set_active_pairing_token(window_token);
    let result = router
        .handle(request(
            &format!("{claim_id}-finish"),
            RequestKind::PairingClaim,
            device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    (claim, result)
}

async fn finish_standalone(
    router: &HostRouter,
    device: &mut Device,
    claim_id: &str,
) -> whalerein_proto::PairingClaim {
    use whalerein_proto::{PairingClaimResult, PairingClaimStatus};
    // The desktop shell attaches its Pairing-window completion hook, which is
    // what makes the displayed invitation the admission proof.
    router.set_pairing_completion_hook(Some(Arc::new(|_| {})));
    let (claim, result) =
        exchange_standalone(router, device, claim_id, &format!("hash-{claim_id}")).await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let approved = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    // The open Pairing window is the owner's consent: FINISH admits the claim
    // directly so Access can authorize and commit in the same round trip.
    assert_eq!(approved.status(), PairingClaimStatus::ApprovedPendingCommit);
    assert!(approved.authorized);
    assert!(!approved.grant_id.is_empty());
    assert!(
        router
            .owner_snapshot(Default::default())
            .pairing_requests
            .is_empty(),
        "an automatically admitted claim never enters an owner approval queue"
    );
    claim
}

/// Drive one Standalone pairing claim through the owner decision and commit.
async fn pair_standalone(
    router: &HostRouter,
    device: &mut Device,
    claim_id: &str,
    generation: u64,
) -> String {
    use whalerein_proto::{PairingClaim, PairingClaimResult, PairingPhase};
    let finish = finish_standalone(router, device, claim_id).await;
    let authorize = PairingClaim {
        phase: PairingPhase::Authorize as i32,
        handshake_message: Vec::new(),
        ..finish
    };
    let result = router
        .handle(request(
            &format!("{claim_id}-authorize"),
            RequestKind::PairingAuthorize,
            device,
            authorize.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(reply.authorized, "{reply:?}");

    let commit = PairingClaim {
        phase: PairingPhase::Commit as i32,
        token_hash: String::new(),
        grant_generation: generation,
        ..authorize
    };
    let result = router
        .handle(request(
            &format!("{claim_id}-commit"),
            RequestKind::PairingAuthorize,
            device,
            commit.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(reply.authorized, "{reply:?}");
    assert!(!reply.grant_id.is_empty());
    device.grant_id.clone_from(&reply.grant_id);
    reply.grant_id
}

/// Try the first handshake step and return its result.
async fn try_handshake(router: &HostRouter, device: &mut Device, request_id: &str) -> HostResult {
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    router
        .handle(request(request_id, RequestKind::Handshake, device, hello))
        .await
        .unwrap()
}

/// A reconnect uses a fresh channel id, as Core does on every reconnect.
async fn reconnect(router: &HostRouter, device: &mut Device, channel_id: &str) {
    device.channel_id = channel_id.to_string();
    device.keys = None;
    device.send = 0;
    device.ready = None;
    establish(router, device).await;
}

#[tokio::test]
async fn catalog_and_sessions_cross_the_encrypted_query_lane() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;

    let catalog = query(
        &router,
        &mut device,
        "q-sources",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("expected a source catalog");
    };
    assert_eq!(catalog.instances.len(), 1);
    assert_eq!(catalog.instances[0].name, "synthetic · reg-a");
    assert_eq!(catalog.instances[0].status, "ready");
    assert!(!catalog.instances[0].agent_id.is_empty());
    assert_eq!(catalog.routing_version, ROUTING_VERSION);

    let sessions = query(
        &router,
        &mut device,
        "q-sessions",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("expected a session list");
    };
    assert_eq!(sessions.sessions.len(), 1);
    assert_eq!(sessions.sessions[0].title, "Session one");
    assert_eq!(
        sessions.sessions[0].instance_id,
        catalog.instances[0].agent_id
    );
}

#[tokio::test]
async fn session_list_paginates_with_a_cursor() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-pages",
            "reg-pages",
            "reg-pages",
            crate::StoreKind::Isolated,
        )
        .with_send()
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_session(crate::synthetic::session(
            "native-2", "Two", true, true, None,
        ))
        .with_session(crate::synthetic::session(
            "native-3", "Three", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-pages").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;

    let first = query(
        &router,
        &mut device,
        "q-page-1",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                limit: 2,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(first) = first.payload.unwrap() else {
        panic!("expected a session list");
    };
    assert_eq!(first.sessions.len(), 2);
    let cursor = first.next_cursor.expect("first page has a cursor");
    assert!(!cursor.is_empty());

    let second = query(
        &router,
        &mut device,
        "q-page-2",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                cursor: Some(cursor),
                limit: 2,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(second) = second.payload.unwrap() else {
        panic!("expected a session list");
    };
    assert_eq!(second.sessions.len(), 1);
    assert!(second.next_cursor.is_none());
}

#[tokio::test]
async fn relay_and_host_mismatch_are_rejected_before_channels() {
    let (_hub, router, device) = fixture().await;
    let mut relay = request("x1", RequestKind::Query, &device, Vec::new());
    relay.relay_version = RELAY_VERSION - 1;
    let result = router.handle(relay).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::ProtocolVersionIncompatible as i32
    );

    let mut host = request("x2", RequestKind::HostClients, &device, Vec::new());
    host.host_id = "other".into();
    let result = router.handle(host).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn incomplete_and_malformed_handshakes_are_rejected() {
    let (_hub, router, device) = fixture().await;
    let result = router
        .handle(request("h1", RequestKind::Handshake, &device, Vec::new()))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    let mut malformed = device;
    malformed.begin(router.host_id());
    let result = router
        .handle(request(
            "h2",
            RequestKind::Handshake,
            &malformed,
            vec![1, 2, 3],
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn a_query_before_handshake_is_rejected() {
    let (_hub, router, mut device) = fixture().await;
    let frame = EncryptedFrame {
        channel_id: device.channel_id.clone(),
        nonce: vec![0; 12],
        ciphertext: vec![0; 8],
    };
    let result = router
        .handle(request(
            "q-none",
            RequestKind::Query,
            &device,
            frame.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    device.keys = None;
}

fn list_session(
    native: &str,
    title: &str,
    cwd: Option<&str>,
    updated: i64,
    running: bool,
    archived: bool,
) -> crate::types::SessionSummary {
    let mut session = crate::synthetic::session(native, title, true, true, None);
    session.cwd = cwd.map(str::to_string);
    session.updated_at_unix_ms = updated;
    session.running = running;
    session.archived = archived;
    session
}

async fn session_page(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    request: ListSessions,
) -> whalerein_proto::SessionList {
    let response = query(
        router,
        device,
        id,
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(request)),
        },
    )
    .await;
    let response_payload::Payload::SessionList(list) = response.payload.unwrap() else {
        panic!("session list");
    };
    list
}

async fn attach_two(
    hub: &Hub,
    specs: Vec<crate::synthetic::SyntheticInstanceSpec>,
) -> (Arc<SyntheticAdapter>, Vec<String>) {
    let adapter = Arc::new(SyntheticAdapter::new(specs));
    let _ = hub.register_adapter(adapter.clone());
    let mut instances = Vec::new();
    for registration in ["reg-a", "reg-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
        instances.push(instance.public_id);
    }
    (adapter, instances)
}

#[tokio::test]
async fn list_sessions_aggregates_agents_with_active_first_ordering() {
    let (hub, router, mut device) = fixture().await;
    let (_, instances) = attach_two(
        &hub,
        vec![
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-a",
                "reg-a",
                "reg-a",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "a-old",
                "Old project",
                Some("/work/alpha"),
                10,
                false,
                false,
            ))
            .with_session(list_session(
                "a-active",
                "Active project",
                Some("/work/alpha"),
                5,
                true,
                false,
            )),
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-b",
                "reg-b",
                "reg-b",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "b-latest",
                "Latest archived",
                Some("/work/beta"),
                20,
                false,
                true,
            )),
        ],
    )
    .await;
    establish(&router, &mut device).await;

    // Omitting instance_id aggregates every checked Agent instead of demanding
    // a selection. Archived rows stay hidden by default; archived_count still
    // reports them.
    let page = session_page(
        &router,
        &mut device,
        "q-aggregate",
        ListSessions {
            instance_id: None,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Active project", "Old project"]
    );
    assert_eq!(page.sessions[0].instance_id, instances[0]);
    assert_eq!(page.archived_count, 1);
    assert!(page.next_cursor.is_none());
    // Workspaces are projected before archive filtering: beta is still a
    // project with one (archived) session.
    assert_eq!(
        page.workspaces
            .iter()
            .map(|workspace| (
                workspace.cwd.as_str(),
                workspace.name.as_str(),
                workspace.session_count,
                workspace.active_count,
            ))
            .collect::<Vec<_>>(),
        vec![("/work/beta", "beta", 1, 0), ("/work/alpha", "alpha", 2, 1),]
    );

    // Active-first: running is pinned ahead of a newer idle session.
    let page = session_page(
        &router,
        &mut device,
        "q-with-archived",
        ListSessions {
            instance_id: None,
            include_archived: Some(true),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Active project", "Latest archived", "Old project"]
    );
    assert!(page.sessions[1].archived);
}

#[tokio::test]
async fn list_sessions_filters_by_query_and_exact_cwd() {
    let (hub, router, mut device) = fixture().await;
    attach_two(
        &hub,
        vec![
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-a",
                "reg-a",
                "reg-a",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "a-one",
                "Alpha project",
                Some("/work/alpha"),
                10,
                false,
                false,
            ))
            .with_session(list_session(
                "a-two",
                "Beta project",
                Some("/work/beta"),
                20,
                false,
                false,
            ))
            .with_session(list_session(
                "a-three",
                "Model settings",
                Some("/work/whalerein"),
                40,
                false,
                false,
            )),
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-b",
                "reg-b",
                "reg-b",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "b-one",
                "Gamma",
                Some("/srv/gamma"),
                30,
                false,
                false,
            )),
        ],
    )
    .await;
    establish(&router, &mut device).await;

    // Case-insensitive substring over title and cwd.
    let page = session_page(
        &router,
        &mut device,
        "q-query-title",
        ListSessions {
            query: Some("ALPHA".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Alpha project"]
    );
    let page = session_page(
        &router,
        &mut device,
        "q-query-cwd",
        ListSessions {
            query: Some("GAMMA".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Gamma"]
    );
    // Whitespace-separated terms use AND semantics and may be satisfied by
    // different fields: `whalerein` comes from cwd, `model` from the title.
    let page = session_page(
        &router,
        &mut device,
        "q-query-multiword-cross-field",
        ListSessions {
            query: Some("WHALEREIN   model".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Model settings"]
    );
    // Every term must match; a title-only hit for one Agent cannot satisfy a
    // term that belongs to another.
    let page = session_page(
        &router,
        &mut device,
        "q-query-multiword-and",
        ListSessions {
            query: Some("alpha gamma".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(page.sessions.is_empty());
    let page = session_page(
        &router,
        &mut device,
        "q-query-none",
        ListSessions {
            query: Some("missing".into()),
            ..Default::default()
        },
    )
    .await;
    assert!(page.sessions.is_empty());
    assert!(page.workspaces.is_empty());

    // `cwd` is an exact workspace filter, not a prefix.
    let page = session_page(
        &router,
        &mut device,
        "q-cwd",
        ListSessions {
            cwd: Some("/work/beta".into()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(
        page.sessions
            .iter()
            .map(|session| session.title.as_str())
            .collect::<Vec<_>>(),
        vec!["Beta project"]
    );
    assert_eq!(page.workspaces.len(), 1);
}

#[tokio::test]
async fn list_sessions_binds_cursors_to_the_filter_scope_and_inventory() {
    let (hub, router, mut device) = fixture().await;
    let (adapter, instances) = attach_two(
        &hub,
        vec![
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-a",
                "reg-a",
                "reg-a",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "a-new",
                "New",
                Some("/work/alpha"),
                20,
                false,
                false,
            ))
            .with_session(list_session(
                "a-old",
                "Old",
                Some("/work/alpha"),
                10,
                false,
                false,
            )),
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-b",
                "reg-b",
                "reg-b",
                crate::StoreKind::Isolated,
            )
            .with_session(list_session(
                "b-only",
                "Only",
                Some("/work/beta"),
                5,
                false,
                false,
            )),
        ],
    )
    .await;
    establish(&router, &mut device).await;

    let first = session_page(
        &router,
        &mut device,
        "q-page-1",
        ListSessions {
            limit: 1,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(first.sessions.len(), 1);
    assert_eq!(first.sessions[0].title, "New");
    let cursor = first.next_cursor.expect("more sessions");

    // A different filter scope cannot resume this cursor.
    let host_result = query_host(
        &router,
        &mut device,
        "q-scope-mismatch",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                cursor: Some(cursor.clone()),
                query: Some("old".into()),
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(
        host_result.status,
        whalerein_proto::OnlineStatus::Failed as i32
    );
    assert_eq!(
        host_result.error_code,
        whalerein_proto::ErrorCode::SnapshotRequired as i32
    );

    // The same scope resumes exactly where page 1 stopped.
    let second = session_page(
        &router,
        &mut device,
        "q-page-2",
        ListSessions {
            cursor: Some(cursor),
            limit: 1,
            ..Default::default()
        },
    )
    .await;
    assert_eq!(second.sessions.len(), 1);
    assert_eq!(second.sessions[0].title, "Old");
    let cursor = second.next_cursor.expect("third session");

    // A changed inventory digest rejects the cursor instead of shifting it.
    adapter.set_inventory(
        "reg-a",
        vec![
            list_session("a-new", "New", Some("/work/alpha"), 20, false, false),
            list_session("a-old", "Old", Some("/work/alpha"), 30, false, false),
        ],
    );
    hub.refresh_inventory(&instances[0]).await.unwrap();
    let host_result = query_host(
        &router,
        &mut device,
        "q-inventory-mismatch",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                cursor: Some(cursor),
                limit: 1,
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(
        host_result.error_code,
        whalerein_proto::ErrorCode::SnapshotRequired as i32
    );
}

#[tokio::test]
async fn an_unknown_instance_is_unavailable_for_a_listing() {
    let (hub, router, mut device) = fixture().await;
    let _ = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-unknown-instance",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some("not-a-checked-agent".into()),
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InstanceUnavailable as i32
    );
}

#[tokio::test]
async fn a_cold_inventory_serves_page_one_and_backfills_in_the_background() {
    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_session(list_session(
            "native-1",
            "Cold",
            Some("/work/alpha"),
            10,
            true,
            false,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    // The adapter reports a partial first page and a complete second page.
    adapter.set_inventory_mode("reg-a", crate::synthetic::InventoryMode::StallAfterFirst);
    assert!(!hub.inventory_present(&instance.public_id).unwrap());
    establish(&router, &mut device).await;

    let page = session_page(
        &router,
        &mut device,
        "q-cold",
        ListSessions {
            instance_id: Some(instance.public_id.clone()),
            ..Default::default()
        },
    )
    .await;
    assert_eq!(page.sessions.len(), 1);
    assert_eq!(page.sessions[0].title, "Cold");
    assert_eq!(adapter.list_calls("reg-a"), 1);

    // The cold page is never a reason to block the request on the remaining
    // pages; the background refresh eventually observes the second page.
    let deadline = tokio::time::Instant::now() + Duration::from_secs(5);
    while adapter.list_calls("reg-a") < 2 && tokio::time::Instant::now() < deadline {
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        adapter.list_calls("reg-a") >= 2,
        "background inventory backfill never ran"
    );
}

#[tokio::test]
async fn a_listing_with_inventory_never_waits_on_the_adapter() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let gate = crate::Gate::new();
    adapter.set_list_gate("reg-a", Some(gate.clone()));
    let page = tokio::time::timeout(
        Duration::from_secs(2),
        session_page(
            &router,
            &mut device,
            "q-non-blocking",
            ListSessions {
                instance_id: None,
                ..Default::default()
            },
        ),
    )
    .await
    .expect("a warm inventory must be served without an adapter crawl");
    assert_eq!(page.sessions.len(), 1);
    gate.release();
}

#[tokio::test]
async fn unsupported_and_unclassified_payloads_are_typed() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let empty = query_host(
        &router,
        &mut device,
        "q-empty",
        RequestPayload { payload: None },
    )
    .await;
    assert_eq!(
        empty.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    let unsupported = query_host(
        &router,
        &mut device,
        "q-unsupported",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadPendingQueue(
                whalerein_proto::ReadPendingQueue {
                    session_id: "0123456789abcdef0123456789abcdef".into(),
                },
            )),
        },
    )
    .await;
    assert_ne!(
        unsupported.error_code,
        whalerein_proto::ErrorCode::UnsupportedCapability as i32
    );
}

#[tokio::test]
async fn send_and_approval_map_into_host_operations() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let instance = catalog.instances[0].agent_id.clone();
    let sessions = query(
        &router,
        &mut device,
        "q-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(instance.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();

    let send = query(
        &router,
        &mut device,
        "q-send",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session.clone(),
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: vec![whalerein_proto::ImageInput {
                        media_type: "image/png".into(),
                        name: "a.png".into(),
                        data: vec![1, 2, 3],
                    }],
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(matches!(
        send.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));

    let approval = query_host(
        &router,
        &mut device,
        "q-approve",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: "ffffffffffffffffffffffffffffffff".into(),
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest: vec![0; 32],
                    expected_version: 1,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        approval.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{approval:?}"
    );
}

#[tokio::test]
async fn host_clients_and_capabilities_are_served() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    let agent_id = hub.owner_catalog().unwrap()[0].public_id.clone();
    let result = router
        .handle(request(
            "hc-1",
            RequestKind::HostClients,
            &device,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );

    establish(&router, &mut device).await;
    let watched = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-hc-watch", &watched).await;
    let clients = router
        .handle(request(
            "hc-2",
            RequestKind::HostClients,
            &device,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        clients.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let clients = whalerein_proto::HostClients::decode(clients.result_body.as_slice()).unwrap();
    assert_eq!(clients.observing_device_ids, vec![PHONE.to_string()]);
    assert_eq!(clients.presence, "known");
    assert_eq!(clients.connected.get(PHONE), Some(&true));

    close_watch(&router, &mut device, "q-hc-unwatch", &watch_id).await;
    let clients = router
        .handle(request(
            "hc-closed",
            RequestKind::HostClients,
            &device,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        clients.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let clients = whalerein_proto::HostClients::decode(clients.result_body.as_slice()).unwrap();
    assert!(clients.observing_device_ids.is_empty());
    let capabilities = query(
        &router,
        &mut device,
        "q-caps",
        RequestPayload {
            payload: Some(request_payload::Payload::GetHostCapabilities(
                whalerein_proto::GetHostCapabilities { agent_id },
            )),
        },
    )
    .await;
    let response_payload::Payload::HostCapabilities(caps) = capabilities.payload.unwrap() else {
        panic!("capabilities");
    };
    assert!(caps.session_create);
    assert!(caps.model_catalog);
}

#[tokio::test]
async fn an_uncertain_command_outcome_is_published_as_unknown() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send()
        .disconnect_after_admit(),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-uncertain-send",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session,
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_message, "operation outcome is uncertain",
        "{result:?}"
    );
}

#[tokio::test]
async fn a_duplicate_command_while_admitted_reports_explicit_in_progress() {
    let (hub, router, mut device) = fixture().await;
    let held = crate::Gate::new();
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .with_execute_gate(held.clone());
    let _ = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let operation = crate::RoutedOperation {
        operation_id: "dup-admitted".into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(
            crate::PublicSessionId::from_hex(session.clone()).unwrap(),
        ),
        kind: crate::OperationKind::Send,
        payload: crate::OperationPayload::Deliver {
            text: "hello".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: crate::DeliveryMode::StartIfIdle,
        },
        deadline_ms: 30_000,
    };
    let owner = DeviceId::parse(PHONE).unwrap();
    let dispatch = tokio::spawn({
        let hub = hub.clone();
        async move { hub.dispatch(&owner, operation).await }
    });
    held.wait_entered().await;

    // The original execution is Admitted and blocked in the adapter. A second
    // request with the same command id must surface the in-progress duplicate
    // as an explicit host_accepted status (with its detail preserved), not as a
    // terminal uncertain outcome.
    let duplicate = command_host_with_id(
        &router,
        &mut device,
        "dup-request",
        "dup-admitted",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session,
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        duplicate.status,
        whalerein_proto::OnlineStatus::HostAccepted as i32,
        "{duplicate:?}"
    );
    assert_eq!(
        duplicate.error_code,
        ErrorCode::Conflict as i32,
        "{duplicate:?}"
    );
    assert_eq!(
        duplicate.error_message, "operation is still in progress",
        "{duplicate:?}"
    );

    held.release();
    let first = dispatch.await.unwrap().unwrap();
    assert_eq!(first.state, crate::ReceiptState::Confirmed);
}

/// After a Host reconnect its connection-scoped channels are cleared. A
/// command retry arriving before the Device channel is reinstalled is a
/// pre-dispatch transport condition: it reports the structured retryable
/// `channel_replaced` class instead of a terminal Unauthorized rejection.
#[tokio::test]
async fn a_missing_channel_command_after_reconnect_is_a_retryable_predispatch_outcome() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    router.reset_connection();
    let result = command_host_with_id(
        &router,
        &mut device,
        "q-reconnect-command",
        "c-reconnect-command",
        send_command_payload("0123456789abcdef0123456789abcdef"),
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::ChannelReplaced as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_message, "channel is not installed",
        "{result:?}"
    );

    // A query on the same lost channel keeps its existing wire class; only the
    // durable command path is ambiguous after a reconnect.
    let query = query_host(
        &router,
        &mut device,
        "q-reconnect-query",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(
        query.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32,
        "{query:?}"
    );
}

/// A missing-channel command retry whose journal entry is still Admitted keeps
/// the documented duplicate answer: explicit in-progress (`host_accepted`).
#[tokio::test]
async fn a_missing_channel_command_with_an_admitted_journal_reports_in_progress() {
    let (hub, router, mut device) = fixture().await;
    let held = crate::Gate::new();
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .with_execute_gate(held.clone());
    let _ = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let operation = crate::RoutedOperation {
        operation_id: "missing-channel-admitted".into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(
            crate::PublicSessionId::from_hex(session.clone()).unwrap(),
        ),
        kind: crate::OperationKind::Send,
        payload: crate::OperationPayload::Deliver {
            text: "hello".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: crate::DeliveryMode::StartIfIdle,
        },
        deadline_ms: 30_000,
    };
    let owner = DeviceId::parse(PHONE).unwrap();
    let dispatch = tokio::spawn({
        let hub = hub.clone();
        async move { hub.dispatch(&owner, operation).await }
    });
    held.wait_entered().await;
    router.reset_connection();

    let duplicate = command_host_with_id(
        &router,
        &mut device,
        "q-missing-channel-admitted",
        "missing-channel-admitted",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        duplicate.status,
        whalerein_proto::OnlineStatus::HostAccepted as i32,
        "{duplicate:?}"
    );
    assert_eq!(
        duplicate.error_code,
        whalerein_proto::ErrorCode::Conflict as i32,
        "{duplicate:?}"
    );
    assert_eq!(
        duplicate.error_message, "operation is still in progress",
        "{duplicate:?}"
    );

    held.release();
    let first = dispatch.await.unwrap().unwrap();
    assert_eq!(first.state, crate::ReceiptState::Confirmed);
}

/// `GetCommandResult` must distinguish an in-flight journal admission from an
/// unconfirmed terminal outcome. An `Admitted` row is the explicit nonterminal
/// `host_accepted` state (the same answer a duplicate command submission
/// receives); reporting `unknown` makes a polling client
/// (`await_command_result`) settle the command as uncertain while its native
/// call is still running and about to confirm.
#[tokio::test]
async fn a_command_result_while_admitted_reports_in_progress() {
    let (hub, router, mut device) = fixture().await;
    let held = crate::Gate::new();
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .with_execute_gate(held.clone());
    let _ = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let operation = crate::RoutedOperation {
        operation_id: "result-admitted".into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(crate::PublicSessionId::from_hex(session).unwrap()),
        kind: crate::OperationKind::Send,
        payload: crate::OperationPayload::Deliver {
            text: "hello".into(),
            images: Vec::new(),
            files: Vec::new(),
            remote_refs: Vec::new(),
            mode: crate::DeliveryMode::StartIfIdle,
        },
        deadline_ms: 30_000,
    };
    let owner = DeviceId::parse(PHONE).unwrap();
    let dispatch = tokio::spawn({
        let hub = hub.clone();
        async move { hub.dispatch(&owner, operation).await }
    });
    held.wait_entered().await;

    let in_progress =
        command_result_view(&router, &mut device, "q-result-admitted", "result-admitted").await;
    assert!(
        in_progress.found,
        "the admitted journal row must be found: {in_progress:?}"
    );
    assert_eq!(
        in_progress.status,
        whalerein_proto::OnlineStatus::HostAccepted as i32,
        "an Admitted journal row is in progress, not an unconfirmed terminal outcome: {in_progress:?}"
    );
    assert_eq!(
        in_progress.error_code,
        whalerein_proto::ErrorCode::Unspecified as i32,
        "{in_progress:?}"
    );

    held.release();
    let first = dispatch.await.unwrap().unwrap();
    assert_eq!(first.state, crate::ReceiptState::Confirmed);

    let settled =
        command_result_view(&router, &mut device, "q-result-settled", "result-admitted").await;
    assert_eq!(
        settled.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "the confirmed row must read back as succeeded: {settled:?}"
    );
}

/// The distinct `Unknown` journal state keeps its `unknown` result: only an
/// in-flight admission becomes `host_accepted`, never an unconfirmed outcome.
#[tokio::test]
async fn a_command_result_for_an_unknown_journal_row_stays_unknown() {
    let (hub, router, mut device) = fixture().await;
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .disconnect_after_admit();
    let _ = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = command_host_with_id(
        &router,
        &mut device,
        "q-result-unknown",
        "result-unknown",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "{first:?}"
    );

    let result = command_result_view(
        &router,
        &mut device,
        "q-result-unknown-view",
        "result-unknown",
    )
    .await;
    assert!(result.found, "{result:?}");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "an unconfirmed terminal outcome must stay unknown: {result:?}"
    );
}

/// A native send that succeeded but whose durable outcome could not be
/// recorded must not be reported as a definite failure: `failed` is final for
/// Access, so a caller would retry a send that already happened. The outcome
/// is uncertain (`unknown`) and the admitted journal row still fences a
/// duplicate retry from executing twice.
#[tokio::test]
async fn a_journal_finish_failure_after_a_confirmed_send_is_not_a_definite_failure() {
    let (hub, router, mut device) = fixture().await;
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send();
    let source = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    // Fail the durable outcome write after the adapter accepted the send. The
    // admitted journal row and the native effect both exist; only the terminal
    // outcome could not be persisted.
    let database = hub.config().state_dir.join("hub-state.sqlite");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_journal_finish
             BEFORE UPDATE OF state ON journal
             BEGIN
                 SELECT RAISE(ABORT, 'injected journal finish failure');
             END;",
        )
        .unwrap();
    drop(connection);

    let reply = command_host_with_id(
        &router,
        &mut device,
        "q-finish-failure",
        "finish-failure",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        source.execute_count("reg-a"),
        1,
        "the send reached the source before the outcome write failed"
    );
    assert_eq!(
        reply.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "an invoked send with an unrecorded outcome is uncertain, never a definite failure: {reply:?}"
    );
    assert_eq!(
        reply.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32,
        "{reply:?}"
    );
    assert_eq!(
        reply.error_message, "operation outcome is uncertain",
        "{reply:?}"
    );

    // The admitted row still fences a duplicate retry, so the caller never
    // re-executes the already-applied send.
    let retry = command_host_with_id(
        &router,
        &mut device,
        "q-finish-failure-retry",
        "finish-failure",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        retry.status,
        whalerein_proto::OnlineStatus::HostAccepted as i32,
        "{retry:?}"
    );
    assert_eq!(
        retry.error_code,
        whalerein_proto::ErrorCode::Conflict as i32,
        "{retry:?}"
    );
    assert_eq!(
        source.execute_count("reg-a"),
        1,
        "a duplicate retry of an unrecorded send must not execute twice"
    );
}

/// The same post-invocation outcome-write failure on a Fork keeps the
/// reconciliation contract: the immediate reply is the `UNKNOWN` lifecycle
/// receipt carrying the parent reconcile key (matching a recovered unknown
/// fork), not a definite failure or an in-progress duplicate.
#[tokio::test]
async fn a_journal_finish_failure_after_fork_reports_an_unknown_lifecycle_receipt() {
    let (hub, router, mut device) = fixture().await;
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "Session", true, true, None,
    ))
    .with_send();
    let source = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let database = hub.config().state_dir.join("hub-state.sqlite");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_fork_journal_finish
             BEFORE UPDATE OF state ON journal
             BEGIN
                 SELECT RAISE(ABORT, 'injected journal finish failure');
             END;",
        )
        .unwrap();
    drop(connection);

    let reply = command_reply(
        &router,
        &mut device,
        "q-fork-finish-failure",
        "fork-finish-failure",
        RequestPayload {
            payload: Some(request_payload::Payload::ForkSession(
                whalerein_proto::ForkSession {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::LifecycleReceipt(receipt)) = reply.payload else {
        panic!("expected an uncertain fork lifecycle receipt: {reply:?}");
    };
    assert_eq!(receipt.operation, "fork");
    assert_eq!(
        receipt.disposition,
        whalerein_proto::LifecycleDisposition::Unknown as i32,
        "{receipt:?}"
    );
    assert_eq!(receipt.reason_code, "NATIVE_OUTCOME_UNCERTAIN");
    assert_eq!(receipt.reconcile_mode, "PARENT_SESSION_ID");
    assert_eq!(receipt.reconcile_key, session);
    assert_eq!(receipt.operation_id, "fork-finish-failure");
    assert_eq!(
        source.execute_count("reg-a"),
        1,
        "the fork reached the source before the outcome write failed"
    );
}

/// An approval decision that the source applied but whose journal outcome
/// could not be recorded is reported as uncertain, not as a definite failure
/// that would invite a re-decision; the adapter is invoked exactly once.
#[tokio::test]
async fn a_journal_finish_failure_after_an_approval_keeps_the_command_uncertain() {
    let (hub, router, mut device) = fixture().await;
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .with_approval(crate::ApprovalRequest {
        native_id: "approval-1".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    });
    let source = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();
    let public_session = crate::PublicSessionId::from_hex(session).unwrap();
    let pending = hub
        .approvals(&device_id, Some(&public_session))
        .await
        .expect("pending approvals");
    let approval = pending.first().expect("pending approval").clone();
    let expected_digest = hex::decode(&approval.digest_hex).expect("approval digest");

    let database = hub.config().state_dir.join("hub-state.sqlite");
    let connection = rusqlite::Connection::open(database).unwrap();
    connection
        .execute_batch(
            "CREATE TRIGGER reject_approval_journal_finish
             BEFORE UPDATE OF state ON journal
             BEGIN
                 SELECT RAISE(ABORT, 'injected journal finish failure');
             END;",
        )
        .unwrap();
    drop(connection);

    let reply = command_host_with_id(
        &router,
        &mut device,
        "q-approval-finish-failure",
        "approval-finish-failure",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: approval.approval_id.as_str().to_owned(),
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest,
                    expected_version: approval.version,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        source.resolve_count("reg-a"),
        1,
        "the native approval decision reached the source before the outcome write failed"
    );
    assert_eq!(
        reply.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "an applied approval whose outcome could not be recorded is uncertain, never a definite failure: {reply:?}"
    );
    assert_eq!(
        reply.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32,
        "{reply:?}"
    );
    assert_eq!(
        reply.error_message, "operation outcome is uncertain",
        "{reply:?}"
    );

    // The journal row stays admitted, so a duplicate re-decision is refused as
    // in progress without invoking the adapter a second time.
    let retry = command_host_with_id(
        &router,
        &mut device,
        "q-approval-finish-failure-retry",
        "approval-finish-failure",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: approval.approval_id.as_str().to_owned(),
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest: hex::decode(&approval.digest_hex).unwrap(),
                    expected_version: approval.version,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        retry.status,
        whalerein_proto::OnlineStatus::HostAccepted as i32,
        "{retry:?}"
    );
    assert_eq!(
        source.resolve_count("reg-a"),
        1,
        "a duplicate approval decision must not resolve the native request twice"
    );
}

/// The durable journal proves the command already completed; a missing-channel
/// retry returns the retryable pre-dispatch class and never re-executes it.
#[tokio::test]
async fn a_missing_channel_command_retry_does_not_replay_a_confirmed_journal_entry() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = command_host_with_id(
        &router,
        &mut device,
        "q-confirmed-retry-original",
        "confirmed-retry",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{first:?}"
    );
    assert_eq!(source.execute_count("reg-a"), 1);

    router.reset_connection();
    let retry = command_host_with_id(
        &router,
        &mut device,
        "q-confirmed-retry-again",
        "confirmed-retry",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        retry.status,
        whalerein_proto::OnlineStatus::Rejected as i32,
        "{retry:?}"
    );
    assert_eq!(
        retry.error_code,
        whalerein_proto::ErrorCode::ChannelReplaced as i32,
        "{retry:?}"
    );
    assert_eq!(retry.error_message, "channel is not installed", "{retry:?}");
    assert_eq!(
        source.execute_count("reg-a"),
        1,
        "a missing-channel retry must not execute the confirmed command again"
    );
}

/// A journal entry already marked Unknown keeps its documented duplicate
/// answer (outer unknown + unavailable) even when the channel is missing.
#[tokio::test]
async fn a_missing_channel_command_with_an_unknown_journal_reports_unknown() {
    let (hub, router, mut device) = fixture().await;
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "reg-a",
        "reg-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ))
    .with_send()
    .disconnect_after_admit();
    let source = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = command_host_with_id(
        &router,
        &mut device,
        "q-unknown-retry-original",
        "unknown-retry",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "{first:?}"
    );
    assert_eq!(
        first.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32,
        "{first:?}"
    );
    assert_eq!(source.execute_count("reg-a"), 1);

    router.reset_connection();
    let retry = command_host_with_id(
        &router,
        &mut device,
        "q-unknown-retry-again",
        "unknown-retry",
        send_command_payload(&session),
    )
    .await;
    assert_eq!(
        retry.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "{retry:?}"
    );
    assert_eq!(
        retry.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32,
        "{retry:?}"
    );
    assert_eq!(
        retry.error_message, "operation outcome is uncertain",
        "{retry:?}"
    );
    assert_eq!(
        source.execute_count("reg-a"),
        1,
        "the unknown journal duplicate must not re-execute"
    );
}

#[test]
fn a_changed_device_key_is_a_reauth_refusal() {
    assert_eq!(
        hub_error(crate::HubError::RecoveryRequired).0,
        ErrorCode::Unauthorized,
        "a key change requires pairing again, not an internal retry"
    );
}

#[tokio::test]
async fn a_reused_command_id_with_a_different_payload_is_a_digest_mismatch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = query_host(
        &router,
        &mut device,
        "q-dup-1",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session.clone(),
                    text: "one".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{first:?}"
    );
    // A retry reusing the same durable command id with a different payload is
    // rejected by the Host's journal digest fence. Both submissions travel on
    // the COMMAND lane now that Query envelopes refuse control payloads.
    let result = command_host_with_id(
        &router,
        &mut device,
        "q-dup-2",
        "q-dup-1",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session,
                    text: "two".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::PayloadDigestMismatch as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn agent_rpcs_refuse_empty_unknown_conflicted_and_offline_targets() {
    use crate::synthetic::SyntheticInstanceSpec;
    use request_payload::Payload;

    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new("process-a", "Web", "ep-a", crate::StoreKind::Isolated)
            .with_models()
            .with_create(),
        SyntheticInstanceSpec::new("process-b", "Web", "ep-b", crate::StoreKind::Isolated)
            .with_models()
            .with_create(),
    ]));
    adapter.set_incarnation("process-b", "inc-2");
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate("process-a").unwrap();
    let first = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&first.public_id, true).unwrap();
    establish(&router, &mut device).await;

    async fn assert_agent_rpcs(
        router: &HostRouter,
        device: &mut Device,
        run: &str,
        agent_id: &str,
        expected: whalerein_proto::ErrorCode,
    ) {
        let payloads = [
            Payload::GetHostCapabilities(whalerein_proto::GetHostCapabilities {
                agent_id: agent_id.into(),
            }),
            Payload::ListModels(whalerein_proto::ListModels {
                agent_id: agent_id.into(),
            }),
            Payload::CreateSession(whalerein_proto::CreateSession {
                agent_id: agent_id.into(),
                ..Default::default()
            }),
            Payload::ListComposerCommands(whalerein_proto::ListComposerCommands {
                agent_id: agent_id.into(),
                session_id: String::new(),
            }),
        ];
        for (index, payload) in payloads.into_iter().enumerate() {
            let request = format!("agent-{run}-{index}");
            let result = query_host(
                router,
                device,
                &request,
                RequestPayload {
                    payload: Some(payload),
                },
            )
            .await;
            assert_eq!(result.error_code, expected as i32, "{request}: {result:?}");
        }
    }

    assert_agent_rpcs(
        &router,
        &mut device,
        "empty",
        "",
        whalerein_proto::ErrorCode::InvalidArgument,
    )
    .await;
    assert_agent_rpcs(
        &router,
        &mut device,
        "unknown",
        "unknown-agent",
        whalerein_proto::ErrorCode::NotFound,
    )
    .await;
    let mut sibling = adapter.candidate("process-b").unwrap();
    sibling.agent_key = candidate.agent_key;
    let conflict = hub.attach_candidate("synthetic", &sibling).await.unwrap();
    assert_eq!(conflict.availability, crate::Availability::Conflict);
    assert_agent_rpcs(
        &router,
        &mut device,
        "conflict",
        &first.public_id,
        whalerein_proto::ErrorCode::Conflict,
    )
    .await;
    hub.mark_offline(&first.public_id).unwrap();
    assert_agent_rpcs(
        &router,
        &mut device,
        "offline",
        &first.public_id,
        whalerein_proto::ErrorCode::Unavailable,
    )
    .await;
}

#[tokio::test]
async fn embedded_probe_tracks_relay_readiness_and_releases_its_router() {
    use crate::observe::health::HealthProbe;

    let (hub, router, _) = fixture().await;
    let router = Arc::new(router);
    let probe = super::RouterHealthProbe {
        router: Arc::downgrade(&router),
    };
    assert!(probe.store_writable());
    assert!(!probe.standalone_ready());
    assert!(!probe.cloud_ready());
    assert_eq!(
        probe.snapshot().cloud.state,
        crate::runtime::CloudState::Connecting
    );

    router.note_cloud_ready();
    assert!(probe.cloud_ready());
    router.note_cloud_lost();
    assert!(!probe.cloud_ready());
    assert_eq!(
        probe.snapshot().cloud.state,
        crate::runtime::CloudState::Degraded
    );

    router.note_transport_stopped();
    assert_eq!(
        probe.snapshot().cloud.state,
        crate::runtime::CloudState::Stopped
    );

    hub.set_authority(
        crate::AuthorityId::standalone("fixture").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    // Binding the placeholder authority alone is not a composed Standalone
    // selection; only the explicit selection makes it ready.
    assert!(!probe.standalone_ready());
    router.select_standalone_service();
    assert!(probe.standalone_ready());
    hub.close();
    assert!(!probe.store_writable());

    drop(router);
    assert!(!probe.store_writable());
    assert!(!probe.standalone_ready());
    assert!(!probe.cloud_ready());
    assert!(probe.snapshot().channels.is_empty());
}

#[tokio::test]
async fn embedded_probe_does_not_count_a_placeholder_standalone_authority_as_ready() {
    use crate::observe::health::HealthProbe;

    // The fixture router was composed for a Cloud-selected Hub. Merely binding
    // the installation-id placeholder as a Standalone authority afterwards is
    // local-state bookkeeping, not a composed Standalone relay: the embedded
    // readiness probe must keep reporting not ready.
    let (hub, router, _) = fixture().await;
    let router = Arc::new(router);
    hub.set_authority(
        crate::AuthorityId::standalone("fixture-placeholder").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let probe = super::RouterHealthProbe {
        router: Arc::downgrade(&router),
    };
    assert!(!probe.cloud_ready());
    assert!(
        !probe.standalone_ready(),
        "a placeholder Standalone authority on a Cloud-composed router is not a ready Standalone service"
    );
}

#[tokio::test]
async fn preview_pressure_drops_the_oldest_preview_and_keeps_control_priority() {
    let live = Arc::new(super::LiveLane::new(2));
    let (sender, mut control) = tokio::sync::mpsc::channel(2);
    let overflow = Arc::new(super::OverflowSignal::new());
    let outbox = super::Outbox {
        sender,
        live: Arc::clone(&live),
        overflow: overflow.clone(),
        direct: None,
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview_trace: None,
    };
    let preview = |device: &str| super::Outbound::Live {
        device_id: device.into(),
        envelope: Default::default(),
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview: None,
    };
    let control_event = |device: &str| super::Outbound::Event {
        device_id: device.into(),
        envelope: Default::default(),
    };
    let alert = || super::Outbound::SessionAlert {
        signal: whalerein_proto::SessionAlertSignal {
            phase: 2,
            ..Default::default()
        },
    };

    assert_eq!(outbox.send(preview("device-1")), Ok(true));
    assert_eq!(outbox.send(preview("device-2")), Ok(true));
    // The lane is full: the incoming preview is kept and the oldest pending
    // preview is evicted (WIRE: "drops the oldest pending preview"), never the
    // newest one and never a control frame.
    assert_eq!(outbox.send(preview("device-3")), Ok(false));
    assert_eq!(live.len(), 2);
    assert_eq!(live.dropped(), 1);
    assert!(
        control.try_recv().is_err(),
        "previews never enter the control queue"
    );
    assert!(
        !overflow.take(),
        "a full live lane is not a control overflow"
    );

    // Control delivery is unaffected by the full live lane.
    assert_eq!(outbox.send(control_event("event-1")), Ok(true));
    assert_eq!(outbox.send(alert()), Ok(true));
    assert!(
        matches!(control.try_recv(), Ok(super::Outbound::Event { device_id, .. }) if device_id == "event-1")
    );
    assert!(
        matches!(control.try_recv(), Ok(super::Outbound::SessionAlert { signal }) if signal.phase == 2)
    );
    assert!(control.try_recv().is_err());
    assert!(!overflow.take(), "control delivery did not overflow");

    // The live lane kept the two newest previews in order.
    assert!(
        matches!(live.pop(), Some(super::Outbound::Live { device_id, .. }) if device_id == "device-2")
    );
    assert!(
        matches!(live.pop(), Some(super::Outbound::Live { device_id, .. }) if device_id == "device-3")
    );
    assert!(live.pop().is_none());

    // Only the full control queue signals the overflow reconnect.
    assert_eq!(outbox.send(control_event("event-2")), Ok(true));
    assert_eq!(outbox.send(control_event("event-3")), Ok(true));
    assert_eq!(outbox.send(control_event("event-4")), Err(()));
    assert!(
        overflow.take(),
        "a full control queue requests the overflow reconnect"
    );
}

#[tokio::test]
async fn a_preview_burst_is_bounded_and_never_empties_the_control_queue() {
    let live = Arc::new(super::LiveLane::new(super::LIVE_OUTBOUND_CAPACITY));
    let (sender, mut control) = tokio::sync::mpsc::channel(1);
    let outbox = super::Outbox {
        sender,
        live: Arc::clone(&live),
        overflow: Arc::new(super::OverflowSignal::new()),
        direct: None,
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview_trace: None,
    };
    let total = (super::LIVE_OUTBOUND_CAPACITY * 100) as u64;
    for index in 0..total {
        let _ = outbox.send(super::Outbound::Live {
            device_id: format!("device-{index}"),
            envelope: Default::default(),
            #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
            preview: None,
        });
    }
    assert_eq!(
        live.len(),
        super::LIVE_OUTBOUND_CAPACITY,
        "the live lane stays bounded through an arbitrarily long preview burst"
    );
    assert_eq!(
        live.dropped(),
        total - super::LIVE_OUTBOUND_CAPACITY as u64,
        "every preview beyond the bound evicts exactly one oldest preview"
    );
    // Control capacity is independent of the preview burst, even at one slot.
    assert_eq!(
        outbox.send(super::Outbound::Event {
            device_id: "device".into(),
            envelope: Default::default(),
        }),
        Ok(true)
    );
    assert!(matches!(
        control.try_recv(),
        Ok(super::Outbound::Event { .. })
    ));
}

/// WIRE's live class is best effort and must never occupy the control queue,
/// displace a control frame or force its overflow reconnect. A preview burst
/// therefore cannot fill the control outbox, delay a session alert, or land in
/// the control receiver.
///
/// Before the dedicated live lane this fails: previews shared the control FIFO,
/// so a 600-frame preview burst filled the 512-slot queue and the next control
/// event and alert were refused with an overflow reconnect.
#[tokio::test]
async fn a_preview_burst_does_not_displace_control_events_or_alerts() {
    let (_hub, router, _device, mut published) = fixture_with_outbox().await;
    let outbox = router.outbox().expect("fixture outbox");
    let overflow = outbox.overflow.clone();
    let live = || super::Outbound::Live {
        device_id: "device".into(),
        envelope: Default::default(),
        #[cfg(all(feature = "benchmark-trace", target_os = "linux"))]
        preview: None,
    };
    // Well past the 512-slot control bound: every preview must stay on the
    // best-effort live lane.
    for _ in 0..600 {
        let _ = outbox.send(live());
    }
    assert_eq!(
        outbox.send(super::Outbound::Event {
            device_id: "device-1".into(),
            envelope: Default::default(),
        }),
        Ok(true),
        "a preview burst must not fill the control outbox"
    );
    assert_eq!(
        outbox.send(super::Outbound::SessionAlert {
            signal: whalerein_proto::SessionAlertSignal {
                phase: 2,
                ..Default::default()
            },
        }),
        Ok(true),
        "a preview burst must not refuse an alert or force its reconnect"
    );
    assert!(
        matches!(published.try_recv(), Ok(super::Outbound::Event { device_id, .. }) if device_id == "device-1"),
        "the control queue must hold the event, not previews"
    );
    assert!(
        matches!(published.try_recv(), Ok(super::Outbound::SessionAlert { signal }) if signal.phase == 2),
        "alerts keep their control-queue order behind the event"
    );
    assert!(
        published.try_recv().is_err(),
        "no preview may enter the control queue"
    );
    assert!(
        tokio::time::timeout(std::time::Duration::from_millis(50), overflow.notified())
            .await
            .is_err(),
        "preview pressure must not request the control overflow reconnect"
    );
}

#[tokio::test]
async fn model_catalog_selects_the_named_agent() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    let agent_id = hub.owner_catalog().unwrap()[0].public_id.clone();
    establish(&router, &mut device).await;
    let models = query(
        &router,
        &mut device,
        "q-models",
        RequestPayload {
            payload: Some(request_payload::Payload::ListModels(
                whalerein_proto::ListModels { agent_id },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::ModelCatalog(catalog)) = models.payload else {
        panic!("model catalog");
    };
    let [group] = catalog.groups.as_slice() else {
        panic!("expected one provider");
    };
    assert_eq!((&*group.id, &*group.name), ("synthetic", "Synthetic"));
    assert_eq!(group.models[0].id, "synthetic-model");
}

#[tokio::test]
async fn a_named_unavailable_instance_is_typed() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-missing",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some("ffffffffffffffffffffffffffffffff".into()),
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InstanceUnavailable as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn an_empty_catalog_is_complete_and_has_no_instances() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-empty-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    assert!(catalog.instances.is_empty());
    assert_eq!(catalog.visibility_generation, 0);
}

#[tokio::test]
async fn an_invalid_device_id_is_rejected_at_handshake() {
    let (_hub, router, mut device) = fixture().await;
    device.id = String::new();
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let result = router
        .handle(request("h-bad", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

#[tokio::test]
async fn pairing_authority_and_self_status_kinds_are_typed() {
    let (_hub, router, device) = fixture().await;
    let pairing = router
        .handle(request(
            "k-pair",
            RequestKind::PairingClaim,
            &device,
            vec![1],
        ))
        .await
        .unwrap();
    assert_eq!(
        pairing.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    let authority = router
        .handle(request("k-auth", RequestKind::Authority, &device, vec![1]))
        .await
        .unwrap();
    assert_eq!(
        authority.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    let status = router
        .handle(request("k-self", RequestKind::SelfStatus, &device, vec![1]))
        .await
        .unwrap();
    assert_eq!(
        status.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    assert!(router
        .handle(request(
            "k-ready",
            RequestKind::AccessReady,
            &device,
            vec![1]
        ))
        .await
        .is_none());
}

#[tokio::test]
async fn interrupt_fork_model_and_create_map_into_operations() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat2",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let instance = catalog.instances[0].agent_id.clone();
    let sessions = query(
        &router,
        &mut device,
        "q-list2",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(instance.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let interrupted = query(
        &router,
        &mut device,
        "q-interrupt",
        RequestPayload {
            payload: Some(request_payload::Payload::Interrupt(
                whalerein_proto::Interrupt {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    assert!(matches!(
        interrupted.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));

    let select = |provider: &str| RequestPayload {
        payload: Some(request_payload::Payload::SelectSessionModel(
            whalerein_proto::SelectSessionModel {
                session_id: session.clone(),
                provider: provider.into(),
                model: "m".into(),
                effort: Some("high".into()),
                instance_id: Some(instance.clone()),
            },
        )),
    };
    let selection = query(&router, &mut device, "q-model", select("p")).await;
    let Some(response_payload::Payload::ModelSelectionReceipt(model)) = &selection.payload else {
        panic!("model selection receipt");
    };
    let choice = model.selected.as_ref().unwrap();
    assert_eq!(choice.provider, "p");
    assert_eq!(choice.model, "m");
    assert_eq!(choice.effort.as_deref(), Some("high"));
    assert_eq!(model.default_persistence, "unconfirmed");
    let recovered = query(
        &router,
        &mut device,
        "q-recover-model",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-model".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert_eq!(
        ResponsePayload::decode(result.result_payload.as_slice()).unwrap(),
        selection
    );
    let rejected = query_host(
        &router,
        &mut device,
        "q-reject-model",
        select("unavailable"),
    )
    .await;
    assert_eq!(
        rejected.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    let forked = query(
        &router,
        &mut device,
        "q-fork",
        RequestPayload {
            payload: Some(request_payload::Payload::ForkSession(
                whalerein_proto::ForkSession {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::LifecycleReceipt(fork) = forked.payload.unwrap() else {
        panic!("fork receipt");
    };
    assert_eq!(fork.operation, "fork");
    assert_eq!(fork.parent_session_id, session);
    assert!(!fork.session_id.is_empty());
    assert_ne!(fork.session_id, session);

    let created = query_host(
        &router,
        &mut device,
        "q-create",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    cwd: Some("/tmp".into()),
                    workspace_id: None,
                    agent_preset: None,
                    preferred_session_id: None,
                    agent_id: instance,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        created.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{created:?}"
    );
}

#[tokio::test]
async fn model_selection_fences_instance_id_to_the_sessions_owner() {
    use crate::synthetic::{session, SyntheticInstanceSpec};
    use std::collections::HashMap;

    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(
        ["reg-a", "reg-b", "reg-c"]
            .into_iter()
            .map(|registration| {
                SyntheticInstanceSpec::new(
                    registration,
                    registration,
                    registration,
                    crate::StoreKind::Isolated,
                )
                .with_send()
                .with_models()
                .with_session(session(
                    &format!("native-{registration}"),
                    "Session",
                    true,
                    true,
                    None,
                ))
            })
            .collect(),
    ));
    hub.register_adapter(adapter.clone()).unwrap();
    let mut agents = HashMap::new();
    for registration in ["reg-a", "reg-b", "reg-c"] {
        let candidate = adapter.candidate(registration).unwrap();
        let agent = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&agent.public_id, true).unwrap();
        hub.refresh_inventory(&agent.public_id).await.unwrap();
        agents.insert(registration, agent.public_id);
    }
    // C is known to the Host but no longer offered in the checked catalog.
    hub.set_checked(&agents["reg-c"], false).unwrap();
    establish(&router, &mut device).await;

    let agent_a = agents["reg-a"].clone();
    let agent_b = agents["reg-b"].clone();
    let agent_c = agents["reg-c"].clone();
    let sessions = query(
        &router,
        &mut device,
        "q-model-sessions",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(agent_a.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();

    let select = |instance_id: Option<&str>| RequestPayload {
        payload: Some(request_payload::Payload::SelectSessionModel(
            whalerein_proto::SelectSessionModel {
                session_id: session.clone(),
                provider: "p".into(),
                model: "m".into(),
                effort: None,
                instance_id: instance_id.map(str::to_owned),
            },
        )),
    };

    // Absent and matching selectors keep their existing success behavior.
    for (name, instance_id) in [("absent", None), ("matching", Some(agent_a.as_str()))] {
        let selected = query(
            &router,
            &mut device,
            &format!("q-model-{name}"),
            select(instance_id),
        )
        .await;
        assert!(
            matches!(
                selected.payload,
                Some(response_payload::Payload::ModelSelectionReceipt(_))
            ),
            "{name} selector must still select the model"
        );
    }

    let before = adapter.execute_count("reg-a");
    // Naming another checked Agent must not silently change A's session.
    let mismatched = query_host(
        &router,
        &mut device,
        "q-model-mismatch",
        select(Some(&agent_b)),
    )
    .await;
    assert_eq!(
        mismatched.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32,
        "a checked but wrong Agent must be fenced: {mismatched:?}"
    );
    // Unknown and unchecked/unshared Agents are not in the checked catalog.
    for (name, instance_id) in [
        ("unknown", "agent-that-does-not-exist"),
        ("unchecked", agent_c.as_str()),
    ] {
        let refused = query_host(
            &router,
            &mut device,
            &format!("q-model-{name}"),
            select(Some(instance_id)),
        )
        .await;
        assert_eq!(
            refused.error_code,
            whalerein_proto::ErrorCode::InstanceUnavailable as i32,
            "{name} selector must be unavailable: {refused:?}"
        );
    }
    assert_eq!(
        adapter.execute_count("reg-a"),
        before,
        "rejected selectors must never reach the native SetModel command"
    );

    let selected = query(
        &router,
        &mut device,
        "q-model-matching-after-refusals",
        select(Some(&agent_a)),
    )
    .await;
    assert!(matches!(
        selected.payload,
        Some(response_payload::Payload::ModelSelectionReceipt(_))
    ));
}

#[derive(Clone, Copy, Debug)]
enum PersistenceRace {
    Uncheck,
    Reincarnate,
    AdvanceGeneration,
}

impl PersistenceRace {
    fn label(self) -> &'static str {
        match self {
            Self::Uncheck => "uncheck",
            Self::Reincarnate => "reincarnate",
            Self::AdvanceGeneration => "advance-generation",
        }
    }
}

/// Move the target out from under an in-flight native call after the adapter
/// has admitted it but before the Host can persist the new session alias.
async fn apply_persistence_race(
    hub: &Hub,
    adapter: &Arc<SyntheticAdapter>,
    agent_id: &str,
    race: PersistenceRace,
) {
    match race {
        PersistenceRace::Uncheck => {
            hub.set_checked(agent_id, false).unwrap();
        }
        PersistenceRace::Reincarnate => {
            adapter.set_incarnation("reg-a", "inc-2");
            let candidate = adapter.candidate("reg-a").unwrap();
            hub.attach_candidate("synthetic", &candidate).await.unwrap();
        }
        PersistenceRace::AdvanceGeneration => {
            let authority = AuthorityId::cloud("acct", "ws").unwrap();
            hub.store()
                .bump_instance_generation(authority.as_str(), agent_id)
                .unwrap();
        }
    }
}

#[tokio::test]
async fn create_session_persistence_races_are_unknown_and_not_replayed() {
    use crate::synthetic::{Gate, SyntheticInstanceSpec};
    use crate::ReceiptState;

    for race in [
        PersistenceRace::Uncheck,
        PersistenceRace::Reincarnate,
        PersistenceRace::AdvanceGeneration,
    ] {
        let (hub, router, mut device) = fixture().await;
        let gate = Gate::new();
        let spec =
            SyntheticInstanceSpec::new("reg-a", "reg-a", "reg-a", crate::StoreKind::Isolated)
                .with_create()
                .with_create_gate(gate.clone());
        let adapter = attach_spec(&hub, spec).await;
        establish(&router, &mut device).await;
        let device_id = DeviceId::parse(PHONE).unwrap();
        let agent_id = hub.catalog(&device_id).expect("catalog").instances[0]
            .public_id
            .clone();
        let operation_id = format!("op-create-{}", race.label());
        let payload = RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    agent_id: agent_id.clone(),
                    ..Default::default()
                },
            )),
        };
        let operation = query_host(&router, &mut device, &operation_id, payload.clone());
        let mutation = async {
            gate.wait_entered().await;
            apply_persistence_race(&hub, &adapter, &agent_id, race).await;
            gate.release();
        };
        let (result, ()) = tokio::join!(operation, mutation);
        assert_eq!(
            result.status,
            whalerein_proto::OnlineStatus::Unknown as i32,
            "{race:?}: a session created before the alias race is uncertain: {result:?}"
        );
        assert_eq!(
            result.error_code,
            whalerein_proto::ErrorCode::Unavailable as i32,
            "{race:?}: {result:?}"
        );
        let recovered = hub
            .recover(&device_id, &operation_id)
            .expect("recover")
            .expect("journal row");
        assert_eq!(
            recovered.state,
            ReceiptState::Unknown,
            "{race:?}: recovery must not report a definite rejection: {recovered:?}"
        );
        let create_result = command_result_view(
            &router,
            &mut device,
            &format!("{operation_id}-result"),
            &operation_id,
        )
        .await;
        assert!(create_result.found);
        assert_eq!(
            create_result.status,
            whalerein_proto::OnlineStatus::Unknown as i32
        );
        assert!(
            create_result.result_payload.is_empty(),
            "{race:?}: Create-Unknown has no parent reconcile identity and must stay generic"
        );
        if matches!(race, PersistenceRace::Uncheck) {
            hub.set_checked(&agent_id, true).unwrap();
        }
        // If a retry wrongly re-dispatches, this permit lets the native create
        // finish so the duplicate is counted instead of hanging the test.
        gate.release();
        let retry = command_host_with_id(
            &router,
            &mut device,
            &format!("{operation_id}-retry"),
            &operation_id,
            payload,
        )
        .await;
        assert_eq!(
            retry.status,
            whalerein_proto::OnlineStatus::Unknown as i32,
            "{race:?}: retry of the same operation must stay uncertain: {retry:?}"
        );
        assert_eq!(
            adapter.create_count("reg-a"),
            1,
            "{race:?}: retry must not create a duplicate native session"
        );
    }
}

#[tokio::test]
async fn fork_persistence_races_are_unknown_and_not_replayed() {
    use crate::synthetic::{session, Gate, SyntheticInstanceSpec};
    use crate::ReceiptState;

    for race in [
        PersistenceRace::Uncheck,
        PersistenceRace::Reincarnate,
        PersistenceRace::AdvanceGeneration,
    ] {
        let (hub, router, mut device) = fixture().await;
        let gate = Gate::new();
        let spec =
            SyntheticInstanceSpec::new("reg-a", "reg-a", "reg-a", crate::StoreKind::Isolated)
                .with_send()
                .with_execute_gate(gate.clone())
                .with_session(session("native-1", "Session", true, true, None));
        let adapter = attach_spec(&hub, spec).await;
        establish(&router, &mut device).await;
        let session = only_session(&router, &mut device).await;
        let device_id = DeviceId::parse(PHONE).unwrap();
        let agent_id = hub.catalog(&device_id).expect("catalog").instances[0]
            .public_id
            .clone();
        let operation_id = format!("op-fork-{}", race.label());
        let payload = RequestPayload {
            payload: Some(request_payload::Payload::ForkSession(
                whalerein_proto::ForkSession {
                    session_id: session.clone(),
                },
            )),
        };
        let operation = query(&router, &mut device, &operation_id, payload.clone());
        let mutation = async {
            gate.wait_entered().await;
            apply_persistence_race(&hub, &adapter, &agent_id, race).await;
            gate.release();
        };
        let (reply, ()) = tokio::join!(operation, mutation);
        let Some(response_payload::Payload::LifecycleReceipt(receipt)) = reply.payload else {
            panic!("{race:?}: expected an uncertain fork lifecycle receipt: {reply:?}");
        };
        assert_eq!(receipt.operation, "fork");
        assert_eq!(
            receipt.disposition,
            whalerein_proto::LifecycleDisposition::Unknown as i32,
            "{race:?}: a forked session created before the alias race is uncertain: {receipt:?}"
        );
        assert_eq!(receipt.reason_code, "NATIVE_OUTCOME_UNCERTAIN");
        assert_eq!(receipt.reconcile_mode, "PARENT_SESSION_ID");
        assert_eq!(receipt.reconcile_key, session);
        assert_eq!(receipt.operation_id, operation_id);
        let recovered = hub
            .recover(&device_id, &operation_id)
            .expect("recover")
            .expect("journal row");
        assert_eq!(
            recovered.state,
            ReceiptState::Unknown,
            "{race:?}: recovery must not report a definite rejection: {recovered:?}"
        );
        if matches!(race, PersistenceRace::Uncheck) {
            hub.set_checked(&agent_id, true).unwrap();
        }
        gate.release();
        let retry = command_reply(
            &router,
            &mut device,
            &format!("{operation_id}-retry"),
            &operation_id,
            payload,
        )
        .await;
        let Some(response_payload::Payload::LifecycleReceipt(receipt)) = retry.payload else {
            panic!("{race:?}: expected an uncertain retried fork receipt: {retry:?}");
        };
        assert_eq!(
            receipt.disposition,
            whalerein_proto::LifecycleDisposition::Unknown as i32,
            "{race:?}: retry of the same fork must stay uncertain: {receipt:?}"
        );
        assert_eq!(receipt.reason_code, "NATIVE_OUTCOME_UNCERTAIN");
        assert_eq!(receipt.reconcile_mode, "PARENT_SESSION_ID");
        assert_eq!(receipt.reconcile_key, session);
        assert_eq!(
            adapter.execute_count("reg-a"),
            1,
            "{race:?}: retry must not fork a second native session"
        );
    }
}

#[tokio::test]
async fn fork_unknown_command_result_retains_parent_reconciliation() {
    use crate::synthetic::{session, Gate, SyntheticInstanceSpec};

    let (hub, router, mut device) = fixture().await;
    let gate = Gate::new();
    let spec = SyntheticInstanceSpec::new("reg-a", "reg-a", "reg-a", crate::StoreKind::Isolated)
        .with_send()
        .with_execute_gate(gate.clone())
        .with_session(session("native-1", "Session", true, true, None));
    let adapter = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();
    let agent_id = hub.catalog(&device_id).expect("catalog").instances[0]
        .public_id
        .clone();
    let operation_id = "op-fork-reconcile-recovery".to_string();
    let payload = RequestPayload {
        payload: Some(request_payload::Payload::ForkSession(
            whalerein_proto::ForkSession {
                session_id: session.clone(),
            },
        )),
    };
    let operation = query(&router, &mut device, &operation_id, payload);
    let mutation = async {
        gate.wait_entered().await;
        apply_persistence_race(&hub, &adapter, &agent_id, PersistenceRace::Uncheck).await;
        gate.release();
    };
    let (reply, ()) = tokio::join!(operation, mutation);
    let Some(response_payload::Payload::LifecycleReceipt(direct)) = reply.payload else {
        panic!("direct fork receipt: {reply:?}");
    };
    assert_eq!(
        direct.disposition,
        whalerein_proto::LifecycleDisposition::Unknown as i32
    );
    assert_eq!(direct.reconcile_mode, "PARENT_SESSION_ID");
    assert_eq!(direct.reconcile_key, session);

    // The original reply was lost (Access kept the outcome unknown). The
    // authoritative recovery probe must carry the same parent reconcile key
    // instead of an empty generic-unknown result.
    let result = command_result_view(
        &router,
        &mut device,
        "q-fork-reconcile-result",
        &operation_id,
    )
    .await;
    assert!(result.found);
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Unknown as i32,
        "{result:?}"
    );
    let payload = ResponsePayload::decode(result.result_payload.as_slice())
        .expect("decode recovered lifecycle payload");
    let Some(response_payload::Payload::LifecycleReceipt(receipt)) = payload.payload else {
        panic!("recovered lifecycle receipt: {payload:?}");
    };
    assert_eq!(receipt.operation, "fork");
    assert_eq!(
        receipt.disposition,
        whalerein_proto::LifecycleDisposition::Unknown as i32
    );
    assert_eq!(receipt.reason_code, "NATIVE_OUTCOME_UNCERTAIN");
    assert_eq!(receipt.reconcile_mode, "PARENT_SESSION_ID");
    assert_eq!(receipt.reconcile_key, session);
    assert_eq!(receipt.operation_id, operation_id);
    assert!(receipt.session_id.is_empty());
    assert!(receipt.parent_session_id.is_empty());
    assert_eq!(
        adapter.execute_count("reg-a"),
        1,
        "recovery must not replay the fork"
    );
}

#[tokio::test]
async fn preferred_create_reuses_the_public_session() {
    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(crate::synthetic::SyntheticAdapter::new(
        ["reg-a", "reg-b"]
            .into_iter()
            .map(|registration| {
                crate::synthetic::SyntheticInstanceSpec::new(
                    registration,
                    registration,
                    registration,
                    crate::StoreKind::Isolated,
                )
                .with_create()
            })
            .collect(),
    ));
    hub.register_adapter(adapter.clone()).unwrap();
    for registration in ["reg-a", "reg-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let agent = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&agent.public_id, true).unwrap();
        hub.refresh_inventory(&agent.public_id).await.unwrap();
    }
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "preferred-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(Default::default())),
        },
    )
    .await;
    let Some(response_payload::Payload::SourceCatalog(catalog)) = catalog.payload else {
        panic!("source catalog");
    };
    let agent_id = catalog.instances[0].agent_id.clone();
    let mut public_id = None;
    for request_id in ["create-first", "create-preferred"] {
        let response = query(
            &router,
            &mut device,
            request_id,
            RequestPayload {
                payload: Some(request_payload::Payload::CreateSession(
                    whalerein_proto::CreateSession {
                        agent_id: agent_id.clone(),
                        preferred_session_id: public_id.clone(),
                        ..Default::default()
                    },
                )),
            },
        )
        .await;
        let Some(response_payload::Payload::LifecycleReceipt(receipt)) = response.payload else {
            panic!("create receipt: {response:?}");
        };
        if let Some(expected) = &public_id {
            assert_eq!(&receipt.session_id, expected);
        } else {
            assert!(!receipt.session_id.is_empty());
            public_id = Some(receipt.session_id);
        }
    }
    let denied = query_host(
        &router,
        &mut device,
        "create-other-agent",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    agent_id: catalog.instances[1].agent_id.clone(),
                    preferred_session_id: public_id,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn missing_create_placement_has_a_terminal_receipt_without_identity() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-preflight-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::SourceCatalog(catalog)) = catalog.payload else {
        panic!("catalog");
    };
    let agent = &catalog.instances[0].agent_id;
    for (error, reason, workspace_id, agent_preset) in [
        (
            crate::AdapterError::CreateWorkspaceNotFound,
            "WORKSPACE_NOT_FOUND",
            Some("missing".into()),
            None,
        ),
        (
            crate::AdapterError::CreatePresetNotFound,
            "PRESET_NOT_FOUND",
            None,
            Some("missing".into()),
        ),
    ] {
        source.fail_next_create("reg-a", error);
        let reply = query(
            &router,
            &mut device,
            reason,
            RequestPayload {
                payload: Some(request_payload::Payload::CreateSession(
                    whalerein_proto::CreateSession {
                        agent_id: agent.clone(),
                        workspace_id,
                        agent_preset,
                        ..Default::default()
                    },
                )),
            },
        )
        .await;
        let Some(response_payload::Payload::LifecycleReceipt(receipt)) = reply.payload else {
            panic!("create preflight receipt");
        };
        assert_eq!(
            receipt.disposition,
            whalerein_proto::LifecycleDisposition::Failed as i32
        );
        assert_eq!(receipt.operation, "create");
        assert_eq!(receipt.phase, "PREFLIGHT");
        assert_eq!(receipt.reason_code, reason);
        assert!(receipt.session_id.is_empty() && receipt.parent_session_id.is_empty());
        assert!(receipt.retryable && !receipt.operation_id.is_empty());
    }
}

/// A native rejection must carry the same typed error class in the immediate
/// reply as in the durable command result. The code is persisted with the
/// journal row, so losing it on the immediate path sends the client to the
/// wrong retry/upgrade action.
fn assert_native_rejection_keeps_its_wire_code(
    reply: &HostResult,
    expected: ErrorCode,
    label: &str,
) {
    assert_eq!(
        reply.error_code, expected as i32,
        "{label}: the immediate reply must keep the rejection class: {reply:?}"
    );
}

#[tokio::test]
async fn a_native_unsupported_create_rejection_keeps_the_unsupported_code() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-unsupported-create-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let agent = catalog.instances[0].agent_id.clone();
    source.fail_next_create("reg-a", crate::AdapterError::Unsupported);

    let reply = query_host(
        &router,
        &mut device,
        "q-native-unsupported-create",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    agent_id: agent,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_native_rejection_keeps_its_wire_code(
        &reply,
        ErrorCode::UnsupportedCapability,
        "native create rejection",
    );

    let recovered = query(
        &router,
        &mut device,
        "q-native-unsupported-create-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-native-unsupported-create".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the rejected command result is durable");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        ErrorCode::UnsupportedCapability as i32,
        "recovery must preserve the same rejection class: {result:?}"
    );
}

#[tokio::test]
async fn a_definitive_create_conflict_keeps_the_conflict_code() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-conflict-create-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let agent = catalog.instances[0].agent_id.clone();
    source.fail_next_create(
        "reg-a",
        crate::AdapterError::Rejected(crate::RejectCode::Conflict),
    );

    let reply = query_host(
        &router,
        &mut device,
        "q-native-conflict-create",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    agent_id: agent,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_native_rejection_keeps_its_wire_code(&reply, ErrorCode::Conflict, "create conflict");

    let recovered = query(
        &router,
        &mut device,
        "q-native-conflict-create-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-native-conflict-create".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the rejected command result is durable");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        ErrorCode::Conflict as i32,
        "recovery must preserve the same rejection class: {result:?}"
    );
}

#[tokio::test]
async fn a_stale_native_approval_rejection_keeps_the_conflict_code() {
    let (hub, router, mut device) = fixture().await;
    let spec = shared_spec("reg-a").with_approval(crate::ApprovalRequest {
        native_id: "approval-1".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard-1".into(),
    });
    let adapter = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let list = query(
        &router,
        &mut device,
        "q-stale-native-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::ApprovalList(list)) = list.payload else {
        panic!("approval list");
    };
    let approval = list.approvals.into_iter().next().expect("pending approval");
    // The source rotates its private guard after the device saw the request.
    // The adapter-owned guard must reject the stale decision.
    adapter.rotate_native_guard("reg-a", "approval-1", "guard-2");
    let reply = query_host(
        &router,
        &mut device,
        "q-stale-native-approve",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: approval.approval_id,
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest: approval.digest,
                    expected_version: approval.version,
                },
            )),
        },
    )
    .await;
    assert_native_rejection_keeps_its_wire_code(
        &reply,
        ErrorCode::Conflict,
        "stale native approval",
    );
    assert_eq!(adapter.resolve_count("reg-a"), 0);

    let recovered = query(
        &router,
        &mut device,
        "q-stale-native-approve-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-stale-native-approve".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the rejected command result is durable");
    assert_eq!(
        result.error_code,
        ErrorCode::Conflict as i32,
        "recovery must preserve the same rejection class: {result:?}"
    );
}

/// Journal rows written by an older build may carry prose in `detail` while
/// their durable `code` already names the rejection class. An immediate
/// duplicate after upgrade must select the same wire code as recovery.
#[tokio::test]
async fn a_legacy_rejected_journal_row_uses_its_durable_code_on_immediate_duplicate() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-legacy-catalog",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let agent = catalog.instances[0].agent_id.clone();
    source.fail_next_create("reg-a", crate::AdapterError::Unsupported);
    let create = || RequestPayload {
        payload: Some(request_payload::Payload::CreateSession(
            whalerein_proto::CreateSession {
                agent_id: agent.clone(),
                ..Default::default()
            },
        )),
    };
    let first = query_host(&router, &mut device, "q-legacy-duplicate", create()).await;
    assert_eq!(
        first.error_code,
        ErrorCode::UnsupportedCapability as i32,
        "the original rejection is typed: {first:?}"
    );

    // Simulate a pre-fix row: the durable code is already correct, but the
    // stored detail is the old free-text source rejection.
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    hub.store()
        .finish_journal(
            &authority,
            &device.grant_id,
            "q-legacy-duplicate",
            crate::store::JournalState::Rejected,
            Some("unsupported"),
            Some("unsupported by source"),
            None,
        )
        .expect("simulate legacy journal row");

    let duplicate = query_host(&router, &mut device, "q-legacy-duplicate", create()).await;
    assert_eq!(
        duplicate.error_code,
        ErrorCode::UnsupportedCapability as i32,
        "the immediate duplicate must use the durable code, not legacy prose: {duplicate:?}"
    );

    let recovered = query(
        &router,
        &mut device,
        "q-legacy-duplicate-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-legacy-duplicate".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the rejected command result is durable");
    assert_eq!(
        result.error_code,
        ErrorCode::UnsupportedCapability as i32,
        "recovery must preserve the same rejection class: {result:?}"
    );
}

/// A pre-dispatch fence rejection must select the same wire class on the
/// immediate reply, durable recovery and immediate duplicate. A live Agent
/// that vanished between admission checks still looks available in stored
/// state, so the final incarnation fence rejects the send as offline; the
/// journal records FailedBeforeDispatch. The canonical detail names the
/// conflict class while retaining the safe fence reason.
#[tokio::test]
async fn a_pre_dispatch_fence_failure_keeps_the_conflict_code_everywhere() {
    let (hub, router, mut device) = fixture().await;
    let source = attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    hub.forget_live_instances_for_test();
    let send = || RequestPayload {
        payload: Some(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: session.clone(),
                text: "hello".into(),
                delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                images: Vec::new(),
                ..Default::default()
            },
        )),
    };
    let command = "q-fenced-send";
    let immediate = query_host(&router, &mut device, command, send()).await;
    let immediate_code = immediate.error_code;

    let recovered = query(
        &router,
        &mut device,
        "q-fenced-send-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: command.into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the fence rejection is durable");
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    let durable_code = result.error_code;

    let duplicate = query_host(&router, &mut device, command, send()).await;
    let duplicate_code = duplicate.error_code;

    assert_eq!(
        (immediate_code, durable_code, duplicate_code),
        (
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
        ),
        "immediate, durable and duplicate fence replies must share one wire class: \
         immediate={immediate:?} durable={result:?} duplicate={duplicate:?}"
    );
    assert!(
        immediate
            .error_message
            .starts_with("target_changed_before_dispatch: "),
        "the canonical detail must retain the safe fence reason: {immediate:?}"
    );
    assert_eq!(
        duplicate.error_message, immediate.error_message,
        "original and duplicate replies must carry the same canonical detail"
    );
    assert_eq!(
        source.execute_count("reg-a"),
        0,
        "the fence rejected the send before any native call"
    );
}

/// A journal row written by an older build may carry prose in the durable
/// detail of a pre-dispatch fence failure while its `code` already names the
/// wire class. The immediate duplicate must select the same code as recovery.
#[tokio::test]
async fn a_legacy_fence_failure_row_uses_its_durable_code_on_immediate_duplicate() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    hub.forget_live_instances_for_test();
    let send = || RequestPayload {
        payload: Some(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: session.clone(),
                text: "hello".into(),
                delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                images: Vec::new(),
                ..Default::default()
            },
        )),
    };
    let command = "q-legacy-fence";
    let first = query_host(&router, &mut device, command, send()).await;
    assert_eq!(
        first.error_code,
        ErrorCode::Conflict as i32,
        "the original fence rejection is typed: {first:?}"
    );

    // Simulate a pre-fix row: the durable code is already correct, but the
    // stored detail is the old free-text fence reason.
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    hub.store()
        .finish_journal(
            &authority,
            &device.grant_id,
            command,
            crate::store::JournalState::FailedBeforeDispatch,
            Some("stale_target"),
            Some("Agent is offline"),
            None,
        )
        .expect("simulate legacy fence row");

    let duplicate = query_host(&router, &mut device, command, send()).await;
    assert_eq!(
        duplicate.error_code,
        ErrorCode::Conflict as i32,
        "the immediate duplicate must use the durable code, not legacy prose: {duplicate:?}"
    );

    let recovered = query(
        &router,
        &mut device,
        "q-legacy-fence-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: command.into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the fence rejection is durable");
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    assert_eq!(
        result.error_code,
        ErrorCode::Conflict as i32,
        "recovery must preserve the same fence class: {result:?}"
    );
}

/// The approval fence path shares the same canonical detail, so its immediate
/// reply, durable recovery and immediate duplicate also agree on `Conflict`.
#[tokio::test]
async fn an_approval_fence_failure_keeps_the_conflict_code_everywhere() {
    let (hub, router, mut device) = fixture().await;
    let spec = shared_spec("reg-a").with_approval(crate::ApprovalRequest {
        native_id: "approval-1".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard-1".into(),
    });
    let adapter = attach_spec(&hub, spec).await;
    establish(&router, &mut device).await;
    let list = query(
        &router,
        &mut device,
        "q-fenced-approval-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::ApprovalList(list)) = list.payload else {
        panic!("approval list");
    };
    let approval = list.approvals.into_iter().next().expect("pending approval");
    hub.forget_live_instances_for_test();
    let resolve = || RequestPayload {
        payload: Some(request_payload::Payload::ResolveApproval(
            whalerein_proto::ResolveApproval {
                approval_id: approval.approval_id.clone(),
                decision: whalerein_proto::ApprovalDecision::Approve as i32,
                expected_digest: approval.digest.clone(),
                expected_version: approval.version,
            },
        )),
    };
    let command = "q-fenced-approval";
    let immediate = query_host(&router, &mut device, command, resolve()).await;
    let immediate_code = immediate.error_code;
    assert_eq!(
        adapter.resolve_count("reg-a"),
        0,
        "the fence rejected the approval before any native call"
    );

    let recovered = query(
        &router,
        &mut device,
        "q-fenced-approval-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: command.into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the fence rejection is durable");
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    let durable_code = result.error_code;

    let duplicate = query_host(&router, &mut device, command, resolve()).await;
    let duplicate_code = duplicate.error_code;
    assert_eq!(
        (immediate_code, durable_code, duplicate_code),
        (
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
        ),
        "immediate, durable and duplicate approval fence replies must share one wire class: \
         immediate={immediate:?} durable={result:?} duplicate={duplicate:?}"
    );
    assert!(
        immediate
            .error_message
            .starts_with("target_changed_before_dispatch: "),
        "the canonical detail must retain the safe fence reason: {immediate:?}"
    );
    assert_eq!(
        duplicate.error_message, immediate.error_message,
        "original and duplicate replies must carry the same canonical detail"
    );
}

/// The question-answer fence path shares the same canonical detail, so its
/// immediate reply, durable recovery and immediate duplicate also agree on
/// `Conflict` without reaching the adapter.
#[tokio::test]
async fn a_question_fence_failure_keeps_the_conflict_code_everywhere() {
    let (hub, router, mut device) = fixture().await;
    let adapter = attach_question_fixture(&hub, question_batch_fixture()).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let list = query(
        &router,
        &mut device,
        "q-fenced-question-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListQuestions(
                whalerein_proto::ListQuestions {
                    session_id: session.clone(),
                    cursor: String::new(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::QuestionPage(page)) = list.payload else {
        panic!("question page");
    };
    let [batch] = page.batches.as_slice() else {
        panic!("one batch expected");
    };
    hub.forget_live_instances_for_test();
    let answer = whalerein_proto::AnswerQuestion {
        session_id: session.clone(),
        batch_id: batch.batch_id.clone(),
        source_epoch: batch.source_epoch.clone(),
        expected_version: batch.version,
        expected_digest: batch.digest.clone(),
        expected_phase: batch.phase,
        answers: vec![
            whalerein_proto::QuestionAnswerItem {
                id: "second".into(),
                selected: vec!["B".into(), "A".into()],
                custom: None,
            },
            whalerein_proto::QuestionAnswerItem {
                id: "first".into(),
                selected: vec!["One".into()],
                custom: None,
            },
        ],
    };
    let submit = || RequestPayload {
        payload: Some(request_payload::Payload::AnswerQuestion(answer.clone())),
    };
    let command = "q-fenced-answer";
    let immediate = query_host(&router, &mut device, command, submit()).await;
    let immediate_code = immediate.error_code;
    assert_eq!(
        adapter.answer_count("batch"),
        0,
        "the fence rejected the answer before any native call"
    );

    let recovered = query(
        &router,
        &mut device,
        "q-fenced-answer-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: command.into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found, "the fence rejection is durable");
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    let durable_code = result.error_code;

    let duplicate = query_host(&router, &mut device, command, submit()).await;
    let duplicate_code = duplicate.error_code;
    assert_eq!(
        (immediate_code, durable_code, duplicate_code),
        (
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
            ErrorCode::Conflict as i32,
        ),
        "immediate, durable and duplicate question fence replies must share one wire class: \
         immediate={immediate:?} durable={result:?} duplicate={duplicate:?}"
    );
    assert!(
        immediate
            .error_message
            .starts_with("target_changed_before_dispatch: "),
        "the canonical detail must retain the safe fence reason: {immediate:?}"
    );
    assert_eq!(
        duplicate.error_message, immediate.error_message,
        "original and duplicate replies must carry the same canonical detail"
    );
}

#[tokio::test]
async fn a_confirmed_create_recovers_its_lifecycle_receipt() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat-recover",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let instance = catalog.instances[0].agent_id.clone();
    let created = query(
        &router,
        &mut device,
        "q-create-recover",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    cwd: Some("/tmp".into()),
                    agent_id: instance,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::LifecycleReceipt(receipt) = created.payload.unwrap() else {
        panic!("create receipt");
    };
    assert_eq!(receipt.operation, "create");
    assert!(!receipt.session_id.is_empty());

    // The original reply was lost; recovery must return the same lifecycle
    // receipt instead of a generic accepted command.
    let recovered = query(
        &router,
        &mut device,
        "q-recover-create",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: receipt.operation_id.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::CommandResult(result) = recovered.payload.unwrap() else {
        panic!("command result");
    };
    assert!(result.found);
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let payload = ResponsePayload::decode(result.result_payload.as_slice()).unwrap();
    let response_payload::Payload::LifecycleReceipt(recovered) = payload.payload.unwrap() else {
        panic!("recovered create result is not a lifecycle receipt");
    };
    assert_eq!(recovered.session_id, receipt.session_id);
    assert_eq!(recovered.operation, "create");
    assert_eq!(recovered.operation_id, receipt.operation_id);
}

#[tokio::test]
async fn a_managed_pairing_claim_creates_the_host_grant() {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingHelloReply,
        PairingPhase,
    };

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut device = Device::new();
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-1");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-1".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p1",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(!reply.authorized);

    let mut payload = vec![0u8; 12288];
    let len = device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let ready = PairingHelloReply::decode(&payload[..len]).unwrap();
    assert_eq!(ready.host_id, "host-1");

    let fingerprint = reply.host_fingerprint.clone();
    let finish = PairingFinish {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        host_fingerprint: fingerprint,
        device_auth_hash: vec![1u8; 32],
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-1".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        grant_generation: 0,
        device_auth_hash: vec![1u8; 32],
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p2",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(!reply.authorized);
    assert!(!reply.device_public_key.is_empty());

    // Access first authorizes the staged candidate, then commits the grant.
    let authorize = PairingClaim {
        claim_id: "claim-1".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Authorize as i32,
        handshake_message: Vec::new(),
        display_name: "Cloud Phone".into(),
        platform: "ios".into(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 30_000,
        grant_generation: 0,
        device_auth_hash: vec![1u8; 32],
    };
    let result = router
        .handle(request(
            "p-auth",
            RequestKind::PairingClaim,
            &device,
            authorize.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(reply.authorized, "{reply:?}");

    let commit = PairingClaim {
        phase: PairingPhase::Commit as i32,
        ..authorize
    };
    let result = router
        .handle(request(
            "p-commit",
            RequestKind::PairingClaim,
            &device,
            commit.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert!(reply.authorized);
    assert!(!reply.grant_id.is_empty());
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_some());

    let paired = router.owner_snapshot(Default::default()).paired_devices;
    assert_eq!(paired.len(), 1);
    assert_eq!(paired[0].display_name, "Cloud Phone");
    assert_eq!(paired[0].platform, "ios");

    // The freshly paired device uses the committed grant to establish its channel.
    device.grant_id = reply.grant_id;
    device.keys = None;
    establish(&router, &mut device).await;
}

#[tokio::test]
async fn pairing_rejects_incomplete_expired_and_unconfirmed_claims() {
    use whalerein_proto::{PairingClaim, PairingPhase};
    let (_hub, router, device) = fixture().await;

    let incomplete = PairingClaim {
        claim_id: String::new(),
        token_hash: "h".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: vec![1],
        device_id: PHONE.into(),
        device_public_key: vec![0; 32],
        expires_at_unix_ms: 0,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p-incomplete",
            RequestKind::PairingClaim,
            &device,
            incomplete.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    let expired = PairingClaim {
        claim_id: "c".into(),
        token_hash: "h".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: vec![1],
        device_id: PHONE.into(),
        device_public_key: vec![0; 32],
        expires_at_unix_ms: 1,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p-expired",
            RequestKind::PairingClaim,
            &device,
            expired.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );

    let orphan_finish = PairingClaim {
        claim_id: "missing".into(),
        token_hash: "h".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: vec![1],
        device_id: PHONE.into(),
        device_public_key: vec![0; 32],
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p-orphan",
            RequestKind::PairingClaim,
            &device,
            orphan_finish.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    let unsupported = PairingClaim {
        phase: PairingPhase::Authorize as i32,
        ..orphan_finish
    };
    let result = router
        .handle(request(
            "p-phase",
            RequestKind::PairingClaim,
            &device,
            unsupported.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn pairing_hello_rejects_bad_noise_and_foreign_identity() {
    use whalerein_proto::{PairingClaim, PairingHello, PairingPhase};
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-x");

    let bad = PairingClaim {
        claim_id: "claim-x".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: vec![7; 16],
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p-bad-noise",
            RequestKind::PairingClaim,
            &device,
            bad.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "other-host".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let foreign = PairingClaim {
        claim_id: "claim-y".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "p-foreign",
            RequestKind::PairingClaim,
            &device,
            foreign.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn pairing_finish_requires_the_confirmed_fingerprint() {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingPhase,
    };
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-f");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-f".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pf-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let finish = PairingFinish {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        host_fingerprint: "00".into(),
        device_auth_hash: Vec::new(),
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-f".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pf-finish",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn listing_sessions_without_an_instance_is_unavailable() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-no-instance",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InstanceUnavailable as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn an_enqueue_delivery_mode_is_forwarded_to_the_source() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat-e",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let sessions = query(
        &router,
        &mut device,
        "q-list-e",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(catalog.instances[0].agent_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let response = query(
        &router,
        &mut device,
        "q-enqueue",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: sessions.sessions[0].session_id.clone(),
                    text: "later".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::EnqueueAfterRun as i32,
                    images: Vec::new(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(matches!(
        response.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
}

#[tokio::test]
async fn creating_without_an_agent_id_is_invalid() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-create-auto",
        RequestPayload {
            payload: Some(request_payload::Payload::CreateSession(
                whalerein_proto::CreateSession {
                    cwd: Some("/tmp".into()),
                    workspace_id: None,
                    agent_preset: None,
                    preferred_session_id: None,
                    agent_id: String::new(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn pairing_finish_must_name_the_pending_device() {
    use whalerein_proto::{PairingClaim, PairingClaimResult, PairingHello, PairingPhase};
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-d");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-d".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: device.public[..32].to_vec(),
        device_pq_public_key: device.public[32..].to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pd-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let finish = PairingClaim {
        claim_id: "claim-d".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: vec![1, 2, 3],
        device_id: "other".into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pd-finish",
            RequestKind::PairingClaim,
            &device,
            finish.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn models_with_unknown_agent_are_not_found() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "q-models-none",
        RequestPayload {
            payload: Some(request_payload::Payload::ListModels(
                whalerein_proto::ListModels {
                    agent_id: "unknown-agent".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn pairing_finish_rejects_a_key_other_than_the_claimed_one() {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingPhase,
    };
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-k");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-k".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        // The claim names a key that the Noise transcript will not prove.
        device_public_key: vec![9u8; 32],
        device_pq_public_key: vec![9u8; 1952],
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: vec![5; 32],
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pk-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let fingerprint = reply.host_fingerprint.clone();
    let finish = PairingFinish {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        host_fingerprint: fingerprint,
        device_auth_hash: vec![5; 32],
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-k".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: vec![9u8; 32],
        device_pq_public_key: vec![9u8; 1952],
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: vec![5; 32],
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pk-finish",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn malformed_envelopes_and_authorize_requests_are_handled() {
    let (_hub, router, device) = fixture().await;
    let mut empty = request("", RequestKind::Query, &device, Vec::new());
    empty.request_id = String::new();
    assert!(router.handle(empty).await.is_none());
    let mut long = request("long", RequestKind::Query, &device, Vec::new());
    long.request_id = "x".repeat(129);
    assert!(router.handle(long).await.is_none());

    let authorize = router
        .handle(request(
            "k-authorize",
            RequestKind::PairingAuthorize,
            &device,
            vec![1],
        ))
        .await
        .unwrap();
    assert_eq!(
        authorize.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

#[tokio::test]
async fn message_reply_for_an_unknown_submission_is_uncertain() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat-r",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let sessions = query(
        &router,
        &mut device,
        "q-list-r",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(catalog.instances[0].agent_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let reply = query(
        &router,
        &mut device,
        "q-reply",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadMessageReply(
                whalerein_proto::ReadMessageReply {
                    session_id: session.clone(),
                    submitted_message_id: "submitted-1".into(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::MessageReply(reply) = reply.payload.unwrap() else {
        panic!("reply");
    };
    // No history evidence: the Hub must not fabricate a committed identity.
    assert_eq!(
        reply.state,
        whalerein_proto::MessageReplyState::MessageReplyUncertain as i32
    );
    assert!(reply.committed.is_none());
    assert_eq!(reply.submitted_message_id, "submitted-1");
}

#[tokio::test]
async fn a_sent_message_is_committed_and_readable_exactly() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let catalog = query(
        &router,
        &mut device,
        "q-cat-send",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("catalog");
    };
    let sessions = query(
        &router,
        &mut device,
        "q-list-send",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(catalog.instances[0].agent_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();

    let sent = query(
        &router,
        &mut device,
        "q-send-reply",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session.clone(),
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: Vec::new(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::CommandAccepted(sent) = sent.payload.unwrap() else {
        panic!("send accepted");
    };
    let submitted = sent.message_id;

    let reply = query(
        &router,
        &mut device,
        "q-reply-sent",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadMessageReply(
                whalerein_proto::ReadMessageReply {
                    session_id: session.clone(),
                    submitted_message_id: submitted.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::MessageReply(reply) = reply.payload.unwrap() else {
        panic!("reply");
    };
    assert_eq!(
        reply.state,
        whalerein_proto::MessageReplyState::MessageReplyCommitted as i32
    );
    let committed = reply.committed.expect("committed reference");
    assert_eq!(committed.message_id, submitted);
    assert_eq!(committed.session.as_ref().unwrap().session_id, session);
    assert!(!committed.source_locator.is_empty());
    assert_eq!(committed.projection_id, super::WATCH_PROJECTION);

    let exact = query(
        &router,
        &mut device,
        "q-exact-reply",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: session.clone(),
                    exact: Some(committed.clone()),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::HistoryPage(page) = exact.payload.unwrap() else {
        panic!("history page");
    };
    assert_eq!(page.projection_id, committed.projection_id);
    let batch = page.batch.expect("batch");
    assert_eq!(batch.projection_id, committed.projection_id);
    assert_eq!(batch.changes.len(), 1);
    let message = batch.changes[0].message.as_ref().expect("message");
    assert_eq!(message.message_id, committed.message_id);
    assert_eq!(message.role, whalerein_proto::MessageRole::User as i32);
}

#[tokio::test]
async fn message_replies_are_scoped_and_typed() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let invalid = query_host(
        &router,
        &mut device,
        "q-reply-bad",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadMessageReply(
                whalerein_proto::ReadMessageReply {
                    session_id: "not-hex".into(),
                    submitted_message_id: "x".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        invalid.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    let missing = query_host(
        &router,
        &mut device,
        "q-reply-missing",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadMessageReply(
                whalerein_proto::ReadMessageReply {
                    session_id: "ffffffffffffffffffffffffffffffff".into(),
                    submitted_message_id: "x".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "{missing:?}"
    );
}

#[tokio::test]
async fn authorize_and_commit_require_a_staged_candidate() {
    use whalerein_proto::{PairingClaim, PairingPhase};
    let (_hub, router, device) = fixture().await;
    for (id, phase) in [
        ("s-auth", PairingPhase::Authorize),
        ("s-commit", PairingPhase::Commit),
    ] {
        let claim = PairingClaim {
            claim_id: "missing".into(),
            token_hash: String::new(),
            phase: phase as i32,
            handshake_message: Vec::new(),
            device_id: PHONE.into(),
            device_public_key: vec![0; 32],
            expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
            grant_generation: 0,
            device_auth_hash: Vec::new(),
            ..Default::default()
        };
        let result = router
            .handle(request(
                id,
                RequestKind::PairingAuthorize,
                &device,
                claim.encode_to_vec(),
            ))
            .await
            .unwrap();
        assert_eq!(
            result.error_code,
            whalerein_proto::ErrorCode::Unauthorized as i32,
            "{id}"
        );
    }
}

#[tokio::test]
async fn a_missing_command_result_is_reported_as_not_found() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let result = query(
        &router,
        &mut device,
        "q-missing-command",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "missing-command".into(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::CommandResult(result) = result.payload.unwrap() else {
        panic!("command result");
    };
    assert!(!result.found);
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Unknown as i32);
}

#[tokio::test]
async fn pairing_finish_binds_the_client_credential() {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingPhase,
    };
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-c");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-c".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pc-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let fingerprint = reply.host_fingerprint.clone();
    let finish = PairingFinish {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        host_fingerprint: fingerprint,
        device_auth_hash: vec![7u8; 32],
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-c".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: vec![8u8; 32],
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pc-finish",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn pairing_rejects_transcripts_that_are_not_pairing_messages() {
    use whalerein_proto::{PairingClaim, PairingClaimResult, PairingHello, PairingPhase};
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-j");
    device.handshake = Device::state(&device.private, &prologue);
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(b"not a pairing hello", &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-j".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pj-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    // A valid hello, then a transcript whose third message is not a
    // PairingFinish payload.
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-j".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "pj-hello-2",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let len = device
        .handshake
        .write_message(b"not a pairing finish", &mut message)
        .unwrap();
    let claim = PairingClaim {
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        ..claim
    };
    let result = router
        .handle(request(
            "pj-finish",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

#[tokio::test]
async fn pairing_finish_must_name_the_host() {
    use whalerein_proto::{
        PairingClaim, PairingClaimResult, PairingFinish, PairingHello, PairingPhase,
    };
    let (_hub, router, mut device) = fixture().await;
    let prologue = crate::transport::crypto::pairing_prologue("host-1", "abcd", "claim-h");
    device.handshake = Device::state(&device.private, &prologue);
    let hello = PairingHello {
        device_id: PHONE.into(),
        host_id: "host-1".into(),
        protocol_version: APPLICATION_PROTOCOL,
        capabilities: None,
        device_nonce: "n".into(),
        display_name: "Phone".into(),
        os: "ios".into(),
    };
    let mut message = vec![0u8; 12288];
    let len = device
        .handshake
        .write_message(&hello.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        claim_id: "claim-h".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Hello as i32,
        handshake_message: message[..len].to_vec(),
        device_id: PHONE.into(),
        device_public_key: Vec::new(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        grant_generation: 0,
        device_auth_hash: Vec::new(),
        ..Default::default()
    };
    let result = router
        .handle(request(
            "ph-hello",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    let reply = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    let mut payload = vec![0u8; 12288];
    device
        .handshake
        .read_message(&reply.handshake_message, &mut payload)
        .unwrap();
    let finish = PairingFinish {
        device_id: PHONE.into(),
        host_id: "other-host".into(),
        host_fingerprint: String::new(),
        device_auth_hash: Vec::new(),
    };
    let len = device
        .handshake
        .write_message(&finish.encode_to_vec(), &mut message)
        .unwrap();
    let claim = PairingClaim {
        phase: PairingPhase::Finish as i32,
        handshake_message: message[..len].to_vec(),
        ..claim
    };
    let result = router
        .handle(request(
            "ph-finish",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn history_reads_return_typed_text_changes() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_send()
        .with_history(vec![
            crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m1".into(),
                delivery_id: None,
                role: "user".into(),
                text: "hello".into(),
                blocks: Vec::new(),
            },
            crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m2".into(),
                delivery_id: None,
                role: "system".into(),
                text: "notice".into(),
                blocks: Vec::new(),
            },
        ])
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-h-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(instance.public_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let page = query(
        &router,
        &mut device,
        "q-history",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: session.clone(),
                    max_messages: 10,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::HistoryPage(page) = page.payload.unwrap() else {
        panic!("history page");
    };
    assert_eq!(page.session.as_ref().unwrap().session_id, session);
    assert!(page.complete);
    let batch = page.batch.unwrap();
    assert_eq!(batch.changes.len(), 2);
    assert_eq!(
        batch.changes[1].message.as_ref().unwrap().role,
        whalerein_proto::MessageRole::Unspecified as i32
    );
    let change = &batch.changes[0];
    let message = change.message.as_ref().unwrap();
    assert_eq!(message.message_id, "m1");
    assert_eq!(message.role, whalerein_proto::MessageRole::User as i32);
    assert!(matches!(
        message.blocks[0].content,
        Some(whalerein_proto::content_block::Content::Text(_))
    ));
}

#[tokio::test]
async fn session_info_and_model_reads_are_served() {
    let (hub, router, mut device) = fixture().await;
    let mut spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-a",
        "Fixture",
        "fp-a",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "session-a",
        "A",
        true,
        true,
        None,
    ));
    let choice = |model: &str| crate::ModelChoice {
        provider: "fixture".into(),
        model: model.into(),
        effort: Some("high".into()),
    };
    spec.model_read = Some(crate::SessionModel {
        pending: Some(choice("pending")),
        last_used: Some(choice("observed")),
        default_selection: Some(choice("fallback")),
        next: Some(choice("pending")),
        default_is_fallback: false,
        pending_known: true,
    });
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![spec]));
    let candidate = adapter.candidate("reg-a").unwrap();
    hub.register_adapter(adapter).unwrap();
    let attached = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&attached.public_id, true).unwrap();
    hub.refresh_inventory(&attached.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-s-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let info = query(
        &router,
        &mut device,
        "q-s-info",
        RequestPayload {
            payload: Some(request_payload::Payload::GetSession(
                whalerein_proto::GetSession {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::SessionInfo(info) = info.payload.unwrap() else {
        panic!("session info");
    };
    assert_eq!(info.session_id, session);
    assert!(info.source_capabilities.is_some());

    let model = query(
        &router,
        &mut device,
        "q-s-model",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadSessionModel(
                whalerein_proto::ReadSessionModel {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::SessionModel(model)) = model.payload else {
        panic!("session model");
    };
    assert!(model.pending_known);
    assert!(!model.default_is_fallback);
    assert_eq!(model.next.as_ref().unwrap().model, "pending");
    assert_eq!(model.pending, model.next);
    assert_eq!(model.last_used.unwrap().model, "observed");
    assert_eq!(model.default_selection.unwrap().model, "fallback");

    let missing = query_host(
        &router,
        &mut device,
        "q-s-missing",
        RequestPayload {
            payload: Some(request_payload::Payload::GetSession(
                whalerein_proto::GetSession {
                    session_id: "ffffffffffffffffffffffffffffffff".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32
    );
}

#[tokio::test]
async fn approvals_are_listed_and_typed() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let list = query(
        &router,
        &mut device,
        "q-a-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(list) = list.payload.unwrap() else {
        panic!("approval list");
    };
    assert!(list.approvals.is_empty());

    let sessions = query(
        &router,
        &mut device,
        "q-a-sessions",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let scoped = query(
        &router,
        &mut device,
        "q-a-scoped",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: sessions.sessions[0].session_id.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(scoped) = scoped.payload.unwrap() else {
        panic!("scoped approvals");
    };
    assert!(scoped.approvals.is_empty());

    let missing = query_host(
        &router,
        &mut device,
        "q-a-get",
        RequestPayload {
            payload: Some(request_payload::Payload::GetApproval(
                whalerein_proto::GetApproval {
                    approval_id: "ffffffffffffffffffffffffffffffff".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32
    );

    let approval = super::proto_approval(crate::RoutedApproval {
        approval_id: crate::PublicApprovalId::from_hex("0123456789abcdef0123456789abcdef").unwrap(),
        session: crate::PublicSessionId::from_hex("fedcba9876543210fedcba9876543210").unwrap(),
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: 2,
        digest_hex: "00".repeat(32),
        instance: "instance-1".into(),
        decision: Some("approve".into()),
        outcome: None,
    });
    assert_eq!(approval.digest.len(), 32);
    assert_eq!(
        approval.state,
        whalerein_proto::ApprovalState::Approved as i32
    );
    assert_eq!(
        approval.decision,
        whalerein_proto::ApprovalDecision::Approve as i32
    );
}

/// A scoped (session_id) read targets one Agent, so a definite source refusal
/// keeps its wire class instead of collapsing into an internal failure and a
/// transient transport failure stays retryable internal. An unscoped read is
/// best-effort and degrades the failing Agent away instead of failing the
/// whole inbox.
#[tokio::test]
async fn approval_list_preserves_definite_source_classes() {
    type ApprovalFailureCase = (fn() -> crate::AdapterError, ErrorCode, &'static str);
    let cases: [ApprovalFailureCase; 3] = [
        (
            || crate::AdapterError::ResponseTooLarge,
            ErrorCode::PayloadTooLarge,
            "source response exceeds the transport budget",
        ),
        (
            || crate::AdapterError::Unsupported,
            ErrorCode::UnsupportedCapability,
            "unsupported",
        ),
        (
            || crate::AdapterError::Transport("socket closed".into()),
            ErrorCode::Internal,
            "approval list failed (transport)",
        ),
    ];
    for (index, (error, expected_code, expected_detail)) in cases.into_iter().enumerate() {
        let (hub, router, mut device) = fixture().await;
        let spec = shared_spec("reg-a")
            .with_approval(crate::ApprovalRequest {
                native_id: "approval-error".into(),
                session: crate::NativeSessionId("native-1".into()),
                turn: None,
                tool_name: "shell".into(),
                call_id: "call-error".into(),
                reason: "run".into(),
                version: 1,
                expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
                native_guard: "guard-error".into(),
            })
            .with_approval_list_error(error);
        let _ = attach_spec(&hub, spec).await;
        establish(&router, &mut device).await;
        let sessions = query(
            &router,
            &mut device,
            &format!("q-approval-sessions-{index}"),
            RequestPayload {
                payload: Some(request_payload::Payload::ListSessions(ListSessions {
                    instance_id: None,
                    ..Default::default()
                })),
            },
        )
        .await;
        let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
            panic!("sessions");
        };
        let result = query_host(
            &router,
            &mut device,
            &format!("q-approval-error-{index}"),
            RequestPayload {
                payload: Some(request_payload::Payload::ListApprovals(
                    whalerein_proto::ListApprovals {
                        session_id: sessions.sessions[0].session_id.clone(),
                    },
                )),
            },
        )
        .await;
        assert_eq!(
            result.error_code, expected_code as i32,
            "case {index}: {result:?}"
        );
        assert!(
            result.error_message.ends_with(expected_detail),
            "case {index}: {result:?}"
        );
        // The unscoped combined inbox must not inherit that failure.
        let combined = query(
            &router,
            &mut device,
            &format!("q-approval-combined-{index}"),
            RequestPayload {
                payload: Some(request_payload::Payload::ListApprovals(
                    whalerein_proto::ListApprovals {
                        session_id: String::new(),
                    },
                )),
            },
        )
        .await;
        let response_payload::Payload::ApprovalList(combined) = combined.payload.unwrap() else {
            panic!("combined approvals");
        };
        assert!(
            combined.approvals.is_empty(),
            "case {index}: the failing Agent degrades out of the combined inbox"
        );
    }
}

#[tokio::test]
async fn question_interest_gets_a_descriptor_and_a_complete_empty_page() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-q-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let ready = query(
        &router,
        &mut device,
        "q-q-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: false,
                        questions: true,
                    }),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    let descriptor = ready.questions.expect("question descriptor");
    assert_eq!(
        descriptor.availability,
        whalerein_proto::QuestionAvailability::Available as i32
    );
    let stamp = descriptor.stamp.expect("stamp");

    let page = query(
        &router,
        &mut device,
        "q-q-page",
        RequestPayload {
            payload: Some(request_payload::Payload::ListQuestions(
                whalerein_proto::ListQuestions {
                    session_id: session.clone(),
                    cursor: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::QuestionPage(page) = page.payload.unwrap() else {
        panic!("question page");
    };
    assert!(page.complete);
    assert!(page.batches.is_empty());
    assert_eq!(page.stamp.as_ref().unwrap(), &stamp);

    let missing = query_host(
        &router,
        &mut device,
        "q-q-get",
        RequestPayload {
            payload: Some(request_payload::Payload::GetQuestion(
                whalerein_proto::GetQuestion {
                    session_id: session,
                    batch_id: "ffffffffffffffffffffffffffffffff".into(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::NotFound as i32
    );
}

#[tokio::test]
async fn revocation_cancels_an_active_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-rv-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    query(
        &router,
        &mut device,
        "q-rv-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    let notice = whalerein_proto::RevocationNotice {
        replay_id: "replay-2".into(),
        device_ids: vec![PHONE.into()],
        r#final: true,
        revoked_at_unix_ms: 1,
        grant_generations: Default::default(),
    };
    router
        .handle(request(
            "rv-1",
            RequestKind::Revocation,
            &device,
            notice.encode_to_vec(),
        ))
        .await
        .unwrap();
    let check = query_host(
        &router,
        &mut device,
        "rv-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        check.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

async fn serve_relay_bytes(bytes: Vec<u8>) -> (String, tokio::task::JoinHandle<()>) {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let body = bytes.clone();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 8192];
        let _ = stream.read(&mut buffer).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
            body.len()
        );
        stream.write_all(response.as_bytes()).await.unwrap();
        stream.write_all(&body).await.unwrap();
        stream.shutdown().await.unwrap();
    });
    (format!("http://{address}"), handle)
}

/// Answer a raw object request with headers only, advertising a declared body
/// length that is larger than the Host's legacy-reference cap.
async fn serve_relay_headers_only(content_length: usize) -> (String, tokio::task::JoinHandle<()>) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let handle = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 8192];
        let _ = stream.read(&mut buffer).await;
        let response = format!(
            "HTTP/1.1 200 OK\r\ncontent-type: application/octet-stream\r\ncontent-length: {content_length}\r\nconnection: close\r\n\r\n"
        );
        let _ = stream.write_all(response.as_bytes()).await;
        let _ = stream.shutdown().await;
    });
    (format!("http://{address}"), handle)
}

/// Serve one S3 access-http style exchange: the object route answers with a
/// download plan and the provider route answers with the payload bytes.
async fn serve_relay_plan(
    payload: Vec<u8>,
    owner: &str,
) -> (String, tokio::task::JoinHandle<Vec<String>>) {
    use base64::Engine as _;
    use sha2::{Digest, Sha256};
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let plan = serde_json::json!({
        "url": format!("http://{address}/provider/object"),
        "headers": [{"name": "x-plan-header", "value": "plan-value"}],
        "expiresAtUnixMs": (crate::util::now_unix_ms() + 60_000).to_string(),
        "ciphertextBytes": payload.len().to_string(),
        "sha256": base64::engine::general_purpose::STANDARD.encode(Sha256::digest(&payload)),
        "ownerNodeId": owner,
    })
    .to_string();
    let handle = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 8192];
            let mut read = 0;
            loop {
                let count = stream.read(&mut buffer[read..]).await.unwrap();
                read += count;
                if String::from_utf8_lossy(&buffer[..read]).contains("\r\n\r\n") {
                    break;
                }
            }
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let (content_type, body) = if index == 0 {
                ("application/json", plan.clone().into_bytes())
            } else {
                ("application/octet-stream", payload.clone())
            };
            let response = format!(
                "HTTP/1.1 200 OK\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.write_all(&body).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    (format!("http://{address}"), handle)
}

#[tokio::test]
async fn referenced_body_fetches_an_s3_download_plan() {
    use sha2::{Digest, Sha256};
    let (_hub, router, device) = fixture().await;
    let payload = vec![9u8; 32];
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        owner_node_id: "access-node-1".into(),
        ciphertext_bytes: payload.len() as u64,
        sha256: Sha256::digest(&payload).to_vec(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        purpose: whalerein_proto::PayloadPurpose::Request as i32,
    };
    let (url, server) = serve_relay_plan(payload, "access-node-1").await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut referenced = request("ref-plan-fetch", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(reference);
    let result = router.handle(referenced).await.unwrap();
    // The plan was followed and its bytes matched the reference, so the body
    // reached request authentication. A plan returned as ciphertext would have
    // failed the length/digest check with InvalidArgument.
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    let requests = tokio::time::timeout(std::time::Duration::from_secs(2), server)
        .await
        .expect("plan server completes")
        .unwrap();
    assert_eq!(requests.len(), 2);
    assert!(requests[1]
        .to_ascii_lowercase()
        .contains("x-plan-header: plan-value"));
}

#[tokio::test]
async fn referenced_bodies_are_fetched_and_verified() {
    use sha2::{Digest, Sha256};

    let (_hub, router, device) = fixture().await;
    let payload = vec![9u8; 32];
    let digest = Sha256::digest(&payload).to_vec();
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        owner_node_id: String::new(),
        ciphertext_bytes: payload.len() as u64,
        sha256: digest,
        expires_at_unix_ms: 0,
        purpose: whalerein_proto::PayloadPurpose::Request as i32,
    };

    let missing = router
        .handle(request(
            "ref-no-access",
            RequestKind::Query,
            &device,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    let mut referenced = request("ref-no-client", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(reference.clone());
    let missing = router.handle(referenced).await.unwrap();
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::Unavailable as i32
    );

    let (url, server) = serve_relay_bytes(payload.clone()).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut referenced = request("ref-fetch", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(reference.clone());
    let result = router.handle(referenced).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    server.await.unwrap();

    let (url, server) = serve_relay_bytes(payload).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut bad = reference.clone();
    bad.sha256 = vec![0u8; 32];
    let mut referenced = request("ref-bad", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(bad);
    let result = router.handle(referenced).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    server.await.unwrap();

    let (url, server) = serve_relay_bytes(vec![9u8; 32]).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut wrong_length = reference.clone();
    wrong_length.ciphertext_bytes = 31;
    let mut referenced = request("ref-length", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(wrong_length);
    let result = router.handle(referenced).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    server.await.unwrap();

    let (url, server) = serve_relay_bytes(vec![7u8; 16]).await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let mut no_digest = reference.clone();
    no_digest.sha256.clear();
    no_digest.ciphertext_bytes = 16;
    let mut referenced = request("ref-nodigest", RequestKind::Query, &device, Vec::new());
    referenced.body_reference = Some(no_digest);
    let result = router.handle(referenced).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    server.await.unwrap();
}

#[tokio::test]
async fn a_legacy_referenced_body_over_the_host_cap_is_invalid_argument() {
    let (_hub, router, device) = fixture().await;
    let (url, server) =
        serve_relay_headers_only(crate::transport::access::MAX_LEGACY_REFERENCED_BODY_BYTES + 1)
            .await;
    router.set_access(crate::transport::access::AccessClient::new(url));
    let reference = whalerein_proto::PayloadReference {
        object_id: "0123456789abcdef0123456789abcdef".into(),
        ..Default::default()
    };
    let mut referenced = request(
        "ref-legacy-oversize",
        RequestKind::Query,
        &device,
        Vec::new(),
    );
    referenced.body_reference = Some(reference);
    let result = router.handle(referenced).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    tokio::time::timeout(Duration::from_secs(2), server)
        .await
        .expect("headers-only server completes")
        .unwrap();
}

#[tokio::test]
async fn a_watched_approval_is_listed_with_its_instance() {
    let (hub, router, mut device) = fixture().await;
    let expires = crate::util::now_unix_ms() + 60_000;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_approval(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: expires,
            native_guard: "guard".into(),
        })
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send(),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-wa-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    let before_watch = query(
        &router,
        &mut device,
        "q-wa-passive",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(before_watch) = before_watch.payload.unwrap()
    else {
        panic!("passive approvals");
    };
    assert_eq!(before_watch.approvals.len(), 1);
    query(
        &router,
        &mut device,
        "q-wa-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session,
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: false,
                    }),
                },
            )),
        },
    )
    .await;
    adapter.emit(
        "reg-a",
        crate::SourceEvent::ApprovalRequested(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: expires,
            native_guard: "guard".into(),
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let list = query(
        &router,
        &mut device,
        "q-wa-approvals",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(list) = list.payload.unwrap() else {
        panic!("approvals");
    };
    assert_eq!(list.approvals.len(), 1);
    assert_eq!(
        list.approvals[0].approval_id,
        before_watch.approvals[0].approval_id
    );
    assert_eq!(list.approvals[0].digest, before_watch.approvals[0].digest);
    assert_eq!(list.approvals[0].instance_id, instance.public_id);
    assert_eq!(
        list.approvals[0].review_availability,
        whalerein_proto::ApprovalReviewAvailability::ApprovalReviewUnavailable as i32
    );
}

#[tokio::test]
async fn a_stale_approval_version_is_a_typed_approval_refusal() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_approval(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        })
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send(),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    open_watch(&router, &mut device, "q-stale-watch", &session).await;
    adapter.emit(
        "reg-a",
        crate::SourceEvent::ApprovalRequested(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let list = query(
        &router,
        &mut device,
        "q-stale-approvals",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(list) = list.payload.unwrap() else {
        panic!("approvals");
    };
    let approval = list.approvals.first().expect("pending approval").clone();
    let result = query_host(
        &router,
        &mut device,
        "q-stale-approve",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: approval.approval_id,
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest: approval.digest,
                    expected_version: approval.version + 1,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Failed as i32,
        "{result:?}"
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::ApprovalVersionMismatch as i32,
        "{result:?}"
    );
}

#[tokio::test]
async fn resolving_the_same_approval_twice_is_a_typed_refusal() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_approval(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        })
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send(),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    open_watch(&router, &mut device, "q-twice-watch", &session).await;
    adapter.emit(
        "reg-a",
        crate::SourceEvent::ApprovalRequested(crate::ApprovalRequest {
            native_id: "approval-1".into(),
            session: crate::NativeSessionId("native-1".into()),
            turn: None,
            tool_name: "shell".into(),
            call_id: "call-1".into(),
            reason: "run".into(),
            version: 1,
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
            native_guard: "guard".into(),
        }),
    );
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    let list = query(
        &router,
        &mut device,
        "q-twice-approvals",
        RequestPayload {
            payload: Some(request_payload::Payload::ListApprovals(
                whalerein_proto::ListApprovals {
                    session_id: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::ApprovalList(list) = list.payload.unwrap() else {
        panic!("approvals");
    };
    let approval = list.approvals.first().expect("pending approval").clone();
    let resolve = || whalerein_proto::ResolveApproval {
        approval_id: approval.approval_id.clone(),
        decision: whalerein_proto::ApprovalDecision::Approve as i32,
        expected_digest: approval.digest.clone(),
        expected_version: approval.version,
    };
    let first = query_host(
        &router,
        &mut device,
        "q-twice-first",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(resolve())),
        },
    )
    .await;
    assert_eq!(
        first.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{first:?}"
    );
    let second = query_host(
        &router,
        &mut device,
        "q-twice-second",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(resolve())),
        },
    )
    .await;
    assert_eq!(
        second.error_code,
        whalerein_proto::ErrorCode::ApprovalAlreadyResolved as i32,
        "{second:?}"
    );
}

#[tokio::test]
async fn an_expired_approval_resolve_is_approval_expired() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send(),
    ]));
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let binding = hub.authority().unwrap();
    let store = hub.store();
    let instance = store
        .instance_by_public(binding.authority.as_str(), &instance.public_id)
        .unwrap()
        .unwrap();
    // Seed the stale card directly. The live list filters it, so this
    // assertion does not race the wall clock while opening a connection.
    let alias = store
        .alias_approval(
            binding.authority.as_str(),
            &instance.registration,
            &instance.incarnation,
            &session,
            &crate::ApprovalRequest {
                native_id: "approval-1".into(),
                session: crate::NativeSessionId("native-1".into()),
                turn: None,
                tool_name: "shell".into(),
                call_id: "call-1".into(),
                reason: "fixture".into(),
                version: 1,
                expires_at_unix_ms: crate::util::now_unix_ms() - 1,
                native_guard: "guard".into(),
            },
        )
        .unwrap();
    let card = query(
        &router,
        &mut device,
        "q-exp-card",
        RequestPayload {
            payload: Some(request_payload::Payload::GetApproval(
                whalerein_proto::GetApproval {
                    approval_id: alias.public_id,
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::Approval(approval)) = card.payload else {
        panic!("recorded approval");
    };
    let result = query_host(
        &router,
        &mut device,
        "q-exp-approve",
        RequestPayload {
            payload: Some(request_payload::Payload::ResolveApproval(
                whalerein_proto::ResolveApproval {
                    approval_id: approval.approval_id,
                    decision: whalerein_proto::ApprovalDecision::Approve as i32,
                    expected_digest: approval.digest,
                    expected_version: approval.version,
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::ApprovalExpired as i32,
        "{result:?}"
    );
}

/// A stale approval card stays readable, but its wire state is terminal:
/// an expired pending row projects `EXPIRED`, a native resolution (which
/// records only `outcome`, never a device decision) projects `UNAVAILABLE`,
/// and a recorded decision followed by a definitive `rejected` settlement
/// projects `UNAVAILABLE` without a decision — never the requested `APPROVED`.
#[tokio::test]
async fn stale_approval_reads_project_terminal_states_not_pending() {
    use whalerein_proto::{ApprovalDecision, ApprovalState};

    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        ))
        .with_send(),
    ]));
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let binding = hub.authority().unwrap();
    let store = hub.store();
    let instance = store
        .instance_by_public(binding.authority.as_str(), &instance.public_id)
        .unwrap()
        .unwrap();
    let request = |native: &str, expires_at_unix_ms: i64| crate::ApprovalRequest {
        native_id: native.into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: format!("call-{native}"),
        reason: "fixture".into(),
        version: 1,
        expires_at_unix_ms,
        native_guard: "guard".into(),
    };

    let expired = store
        .alias_approval(
            binding.authority.as_str(),
            &instance.registration,
            &instance.incarnation,
            &session,
            &request("approval-expired", crate::util::now_unix_ms() - 1_000),
        )
        .unwrap();
    let card = query(
        &router,
        &mut device,
        "q-expired-card",
        RequestPayload {
            payload: Some(request_payload::Payload::GetApproval(
                whalerein_proto::GetApproval {
                    approval_id: expired.public_id,
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::Approval(card)) = card.payload else {
        panic!("recorded expired approval");
    };
    assert_eq!(
        card.state,
        ApprovalState::Expired as i32,
        "an expired card must project EXPIRED, not PENDING"
    );

    let resolved = store
        .alias_approval(
            binding.authority.as_str(),
            &instance.registration,
            &instance.incarnation,
            &session,
            &request("approval-resolved", crate::util::now_unix_ms() + 60_000),
        )
        .unwrap();
    store
        .complete_approval(binding.authority.as_str(), &resolved.public_id, "resolved")
        .unwrap();
    let card = query(
        &router,
        &mut device,
        "q-resolved-card",
        RequestPayload {
            payload: Some(request_payload::Payload::GetApproval(
                whalerein_proto::GetApproval {
                    approval_id: resolved.public_id,
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::Approval(card)) = card.payload else {
        panic!("recorded resolved approval");
    };
    assert_eq!(
        card.state,
        ApprovalState::Unavailable as i32,
        "a natively resolved card must project UNAVAILABLE, not PENDING"
    );
    assert_eq!(
        card.decision,
        ApprovalDecision::Unspecified as i32,
        "the Hub never learned the native decision"
    );

    let rejected = store
        .alias_approval(
            binding.authority.as_str(),
            &instance.registration,
            &instance.incarnation,
            &session,
            &request("approval-rejected", crate::util::now_unix_ms() + 60_000),
        )
        .unwrap();
    let grant = store
        .active_grant_for_device(binding.authority.as_str(), PHONE)
        .unwrap()
        .expect("active grant");
    let entry = crate::store::NewJournal {
        grant_id: &grant.grant_id,
        operation_id: "op-approval-rejected",
        digest: "digest",
        kind: "approve",
        instance_public: Some(&instance.public_id),
        public_session: Some(&session),
        incarnation: Some(&instance.incarnation),
    };
    assert!(matches!(
        store
            .admit_approval(
                binding.authority.as_str(),
                &entry,
                &rejected.public_id,
                "approve",
                crate::util::now_unix_ms(),
            )
            .unwrap(),
        crate::store::ApprovalAdmission::Inserted
    ));
    store
        .complete_approval(binding.authority.as_str(), &rejected.public_id, "rejected")
        .unwrap();
    let card = query(
        &router,
        &mut device,
        "q-rejected-card",
        RequestPayload {
            payload: Some(request_payload::Payload::GetApproval(
                whalerein_proto::GetApproval {
                    approval_id: rejected.public_id,
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::Approval(card)) = card.payload else {
        panic!("recorded rejected approval");
    };
    assert_eq!(
        card.state,
        ApprovalState::Unavailable as i32,
        "a definitively rejected settlement must project UNAVAILABLE, not APPROVED"
    );
    assert_eq!(
        card.decision,
        ApprovalDecision::Unspecified as i32,
        "the native call refused the requested approval decision"
    );
}

/// A crash between durable approval admission and the native resolution leaves
/// the alias reserved as decided. Reopening the Hub must release that
/// reservation so the still-pending native approval is listed and actionable
/// again instead of disappearing from every client.
#[tokio::test]
async fn restart_releases_an_interrupted_approval_reservation_and_reopens_the_card() {
    let (hub, router, _device) = fixture().await;
    let device_id = DeviceId::parse(PHONE).unwrap();
    let request = crate::ApprovalRequest {
        native_id: "approval-restart".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        tool_name: "shell".into(),
        call_id: "call-restart".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let spec = crate::synthetic::SyntheticInstanceSpec::new(
        "reg-restart",
        "Restart",
        "fp-restart",
        crate::StoreKind::Isolated,
    )
    .with_approval(request)
    .with_send()
    .with_session(crate::synthetic::session(
        "native-1", "One", true, true, None,
    ));
    let adapter = attach_spec(&hub, spec).await;
    let instance = hub
        .catalog(&device_id)
        .expect("catalog")
        .instances
        .into_iter()
        .next()
        .expect("attached agent");
    let session = hub
        .sessions(&device_id, &instance.public_id)
        .expect("sessions")
        .sessions
        .first()
        .expect("session")
        .session_id
        .clone();
    let pending = hub
        .approvals(&device_id, Some(&session))
        .await
        .expect("pending approvals");
    let approval = pending.first().expect("pending approval").clone();

    // Model a process stopping after the durable reservation and before the
    // native resolution completes.
    let authority = AuthorityId::cloud("acct", "ws").unwrap();
    let grant = hub
        .store()
        .active_grant_for_device(authority.as_str(), PHONE)
        .expect("grant lookup")
        .expect("active grant");
    let instance_row = hub
        .store()
        .instance_by_public(authority.as_str(), &instance.public_id)
        .expect("instance lookup")
        .expect("instance row");
    let entry = crate::store::NewJournal {
        grant_id: &grant.grant_id,
        operation_id: "op-approval-restart",
        digest: "digest",
        kind: "approve",
        instance_public: Some(&instance.public_id),
        public_session: Some(session.as_str()),
        incarnation: Some(instance_row.incarnation.as_str()),
    };
    assert!(matches!(
        hub.store()
            .admit_approval(
                authority.as_str(),
                &entry,
                approval.approval_id.as_str(),
                "approve",
                crate::util::now_unix_ms(),
            )
            .expect("admit approval"),
        crate::store::ApprovalAdmission::Inserted
    ));
    assert!(
        hub.approvals(&device_id, Some(&session))
            .await
            .expect("approvals while admitted")
            .is_empty(),
        "an admitted decision is hidden while the original execution is in flight"
    );

    let state_dir = hub.config().state_dir.clone();
    hub.close();
    drop(router);
    drop(hub);

    let reopened = Hub::open(HubConfig::new(state_dir)).expect("reopen");
    reopened.register_adapter(adapter.clone()).expect("adapter");
    let candidate = adapter.candidate("reg-restart").expect("candidate");
    let reattached = reopened
        .attach_candidate("synthetic", &candidate)
        .await
        .expect("reattach");
    assert_eq!(reattached.public_id, instance.public_id);
    reopened
        .refresh_inventory(&reattached.public_id)
        .await
        .expect("refresh");
    let recovered = reopened
        .command_result(&device_id, "op-approval-restart")
        .expect("command result")
        .expect("journal row");
    assert_eq!(recovered.state, crate::store::JournalState::Unknown);
    let reopened_approvals = reopened
        .approvals(&device_id, Some(&session))
        .await
        .expect("approvals after restart");
    assert_eq!(
        reopened_approvals.len(),
        1,
        "the still-pending native approval must be listed again after a restart"
    );
    assert_eq!(
        reopened_approvals[0].approval_id, approval.approval_id,
        "the stable public approval id is reused"
    );
}

#[tokio::test]
async fn a_watched_question_is_listed_and_answered() {
    let (hub, router, mut device) = fixture().await;
    let request = crate::QuestionRequest {
        native_id: "question-1".into(),
        session: crate::NativeSessionId("native-1".into()),
        turn: None,
        prompt: "Pick one".into(),
        options: vec![crate::QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
        native_guard: "guard".into(),
    };
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_question(request.clone())
        .with_send()
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-wq-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    query(
        &router,
        &mut device,
        "q-wq-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        conversation: true,
                        questions: true,
                    }),
                },
            )),
        },
    )
    .await;
    adapter.emit("reg-a", crate::SourceEvent::QuestionRequested(request));
    tokio::time::sleep(std::time::Duration::from_millis(100)).await;
    // Legacy fallback reads must hide a question whose native expiry passed;
    // it is no longer answerable and must not keep presenting as open.
    let authority = hub.authority().unwrap().authority.as_str().to_string();
    let expired = hub
        .store()
        .alias_question(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            &session,
            &crate::QuestionRequest {
                native_id: "question-expired".into(),
                session: crate::NativeSessionId("native-1".into()),
                turn: None,
                prompt: "Expired question".into(),
                options: vec![crate::QuestionOption {
                    id: "a".into(),
                    label: "Alpha".into(),
                }],
                allows_free_text: false,
                answers: Some(1),
                version: 1,
                expires_at_unix_ms: crate::util::now_unix_ms() - 1_000,
                native_guard: "guard".into(),
            },
        )
        .unwrap();
    let page = query(
        &router,
        &mut device,
        "q-wq-page",
        RequestPayload {
            payload: Some(request_payload::Payload::ListQuestions(
                whalerein_proto::ListQuestions {
                    session_id: session.clone(),
                    cursor: String::new(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::QuestionPage(page) = page.payload.unwrap() else {
        panic!("question page");
    };
    assert_eq!(page.batches.len(), 1);
    let batch = &page.batches[0];
    assert_eq!(batch.questions[0].question, "Pick one");
    assert!(batch.answerable);
    let expired_reply = query_host(
        &router,
        &mut device,
        "q-wq-get-expired",
        RequestPayload {
            payload: Some(request_payload::Payload::GetQuestion(
                whalerein_proto::GetQuestion {
                    session_id: session.clone(),
                    batch_id: expired.public_id.clone(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        expired_reply.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "an expired legacy question must not be readable by public id: {expired_reply:?}"
    );
    let one = query(
        &router,
        &mut device,
        "q-wq-get",
        RequestPayload {
            payload: Some(request_payload::Payload::GetQuestion(
                whalerein_proto::GetQuestion {
                    session_id: batch.session_id.clone(),
                    batch_id: batch.batch_id.clone(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::QuestionBatch(one) = one.payload.unwrap() else {
        panic!("question batch");
    };
    assert_eq!(one.batch_id, batch.batch_id);

    let answer_request = || whalerein_proto::AnswerQuestion {
        session_id: session.clone(),
        batch_id: batch.batch_id.clone(),
        source_epoch: batch.source_epoch.clone(),
        expected_version: batch.version,
        expected_digest: batch.digest.clone(),
        expected_phase: batch.phase,
        answers: vec![whalerein_proto::QuestionAnswerItem {
            id: batch.batch_id.clone(),
            selected: vec!["Alpha".into()],
            custom: None,
        }],
    };
    for (id, reply, expected) in [
        (
            "q-wq-empty",
            whalerein_proto::AnswerQuestion {
                answers: vec![],
                ..answer_request()
            },
            ErrorCode::InvalidArgument,
        ),
        (
            "q-wq-item",
            whalerein_proto::AnswerQuestion {
                answers: vec![whalerein_proto::QuestionAnswerItem {
                    id: "different".into(),
                    ..Default::default()
                }],
                ..answer_request()
            },
            ErrorCode::InvalidArgument,
        ),
        (
            "q-wq-version",
            whalerein_proto::AnswerQuestion {
                expected_version: batch.version + 1,
                ..answer_request()
            },
            ErrorCode::Conflict,
        ),
    ] {
        let reply = query_host(
            &router,
            &mut device,
            id,
            RequestPayload {
                payload: Some(request_payload::Payload::AnswerQuestion(reply)),
            },
        )
        .await;
        assert_eq!(reply.error_code, expected as i32);
    }
    let answer = query(
        &router,
        &mut device,
        "q-wq-answer",
        RequestPayload {
            payload: Some(request_payload::Payload::AnswerQuestion(answer_request())),
        },
    )
    .await;
    let response_payload::Payload::QuestionReceipt(receipt) = answer.payload.unwrap() else {
        panic!("question receipt");
    };
    assert_eq!(
        receipt.phase,
        whalerein_proto::QuestionPhase::QuestionSettled as i32
    );
    let recovered = query(
        &router,
        &mut device,
        "q-wq-recover",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-wq-answer".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found);
    let replay = ResponsePayload::decode(result.result_payload.as_slice()).unwrap();
    assert_eq!(
        replay.payload,
        Some(response_payload::Payload::QuestionReceipt(receipt))
    );
    let duplicate = query_host(
        &router,
        &mut device,
        "q-wq-answer-again",
        RequestPayload {
            payload: Some(request_payload::Payload::AnswerQuestion(answer_request())),
        },
    )
    .await;
    assert_eq!(
        duplicate.error_code,
        whalerein_proto::ErrorCode::Conflict as i32,
        "{duplicate:?}"
    );
}

#[tokio::test]
async fn a_failed_result_upload_falls_back_to_inline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (hub, router, mut device) = fixture().await;
    // A paged read may not exceed `max_messages` (clamped to 200), so the
    // fixture fills the bound with large rows: the sealed page still crosses
    // the inline transport budget and exercises the object-upload fallback.
    let history = (0..200)
        .map(|index| crate::HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: format!("m{index}"),
            delivery_id: None,
            role: "user".into(),
            text: "x".repeat(3000),
            blocks: Vec::new(),
        })
        .collect();
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_history(history)
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 65536];
        let _ = stream.read(&mut buffer).await;
        stream
            .write_all(
                b"HTTP/1.1 501 Not Implemented\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    router.set_access(crate::transport::access::AccessClient::new(format!(
        "http://{address}"
    )));

    let sessions = query(
        &router,
        &mut device,
        "q-fb-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let page = query(
        &router,
        &mut device,
        "q-fb-history",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: sessions.sessions[0].session_id.clone(),
                    max_messages: 400,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::HistoryPage(page) = page.payload.unwrap() else {
        panic!("history page");
    };
    assert_eq!(page.batch.unwrap().changes.len(), 200);
    server.await.unwrap();
}

#[tokio::test]
async fn an_unuploadable_result_that_cannot_fit_one_frame_fails_explicitly() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (hub, router, mut device) = fixture().await;
    // 200 rows of 6 KiB text: the sealed page is larger than one 1 MiB
    // transport frame even before envelope overhead, and the failing object
    // store forces the inline fallback path.
    let history = (0..200)
        .map(|index| crate::HistoryMessage {
            origin_attempt: None,
            authored_at_unix_ms: 0,
            message_id: format!("m{index}"),
            delivery_id: None,
            role: "user".into(),
            text: "x".repeat(6_000),
            blocks: Vec::new(),
        })
        .collect();
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_history(history)
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let (mut stream, _) = listener.accept().await.unwrap();
        let mut buffer = vec![0u8; 65536];
        let _ = stream.read(&mut buffer).await;
        stream
            .write_all(
                b"HTTP/1.1 501 Not Implemented\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
            )
            .await
            .unwrap();
    });
    router.set_access(crate::transport::access::AccessClient::new(format!(
        "http://{address}"
    )));

    let sessions = query(
        &router,
        &mut device,
        "q-frame-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let page = query_host(
        &router,
        &mut device,
        "q-frame-history",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: sessions.sessions[0].session_id.clone(),
                    max_messages: 400,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        page.error_code,
        whalerein_proto::ErrorCode::PayloadTooLarge as i32,
        "a result that cannot be uploaded and cannot fit one transport frame must fail explicitly: {page:?}"
    );
    assert!(
        page.result_body.is_empty(),
        "an unpublishable oversized inline body must not be handed to the writer"
    );
    let _ = server.await;
}

#[tokio::test]
async fn a_confirmed_command_is_recoverable_by_id() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_send()
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-rc-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let accepted = query(
        &router,
        &mut device,
        "q-rc-send",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: sessions.sessions[0].session_id.clone(),
                    text: "hello".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: Vec::new(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert!(matches!(
        accepted.payload,
        Some(response_payload::Payload::CommandAccepted(_))
    ));
    let recovered = query(
        &router,
        &mut device,
        "q-rc-result",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-rc-send".into(),
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::CommandResult(result) = recovered.payload.unwrap() else {
        panic!("command result");
    };
    assert!(result.found);
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let payload = ResponsePayload::decode(result.result_payload.as_slice()).unwrap();
    let response_payload::Payload::CommandAccepted(accepted) = payload.payload.unwrap() else {
        panic!("accepted payload");
    };
    assert_eq!(accepted.message_id, "q-rc-send");
}

#[test]
fn source_capabilities_surface_adapter_features() {
    let capabilities = source_capabilities(&[
        "read_history".into(),
        "watch".into(),
        "tool_activity".into(),
        "conversation_notices".into(),
        "attachment_open".into(),
        "live_reasoning".into(),
    ]);
    assert!(capabilities.tool_activity);
    assert!(capabilities.conversation_notices);
    assert!(capabilities.attachments);
    assert!(capabilities.live_reasoning);
}

#[test]
fn rich_history_blocks_map_to_the_wire() {
    let message = crate::HistoryMessage {
        origin_attempt: None,
        authored_at_unix_ms: 123,
        message_id: "m".into(),
        delivery_id: None,
        role: "assistant".into(),
        text: "fallback".into(),
        blocks: vec![
            crate::HistoryBlock::Reasoning { text: "why".into() },
            crate::HistoryBlock::ToolActivity(crate::ToolActivity {
                call_id: "call".into(),
                name: "commandExecution".into(),
                summary: None,
                progress: None,
                stages: vec![crate::ToolStage::Execution],
                result: vec![crate::ToolResultPart::Text {
                    text: "done".into(),
                }],
                outcome: crate::ToolOutcome::Succeeded,
                failure_code: None,
                questions: vec![crate::ToolQuestionPrompt {
                    id: "q1".into(),
                    question: "Pick a color".into(),
                    header: Some("Color".into()),
                    options: vec!["Red".into(), "Blue".into()],
                    multi_select: true,
                }],
            }),
            crate::HistoryBlock::Notice(crate::NoticeContent {
                category: crate::NoticeCategory::Retry,
                state: crate::NoticeState::Started,
                summary: None,
            }),
            crate::HistoryBlock::Attachment(crate::AttachmentContent {
                media_type: "text/plain".into(),
                name: "a.txt".into(),
                size: 1,
                available: true,
                native: Some(crate::NativeAttachmentRef {
                    attachment_id: "private".into(),
                    media_type: "text/plain".into(),
                    width: None,
                    height: None,
                    bytes: None,
                    name: None,
                }),
            }),
        ],
    };
    let projection = super::AttachmentProjection {
        seal: &|_| "sealed".into(),
        cache_key: &|_| "cache-key".into(),
    };
    let message = history_change(message, &projection).message.unwrap();
    assert_eq!(message.authored_at_unix_ms, 123);
    let blocks = message.blocks;
    assert_eq!(blocks.len(), 4);
    assert!(matches!(
        blocks[0].content,
        Some(whalerein_proto::content_block::Content::Reasoning(_))
    ));
    let Some(whalerein_proto::content_block::Content::ToolActivity(activity)) = &blocks[1].content
    else {
        panic!("tool activity block");
    };
    assert_eq!(activity.questions.len(), 1);
    let prompt = &activity.questions[0];
    assert_eq!(prompt.id, "q1");
    assert_eq!(prompt.question, "Pick a color");
    assert_eq!(prompt.header.as_deref(), Some("Color"));
    assert_eq!(prompt.options.len(), 2);
    assert_eq!(prompt.options[0].label, "Red");
    assert!(prompt.multi_select);
    assert!(matches!(
        blocks[2].content,
        Some(whalerein_proto::content_block::Content::Notice(_))
    ));
    let Some(whalerein_proto::content_block::Content::Attachment(attachment)) = &blocks[3].content
    else {
        panic!("attachment block");
    };
    assert_eq!(blocks[3].block_id, "attachment-3");
    assert_eq!(attachment.attachment_ref, "sealed");
    assert_eq!(attachment.cache_key, "cache-key");
}

#[test]
fn history_change_projects_delivery_id_for_user_messages_only() {
    let projection = super::AttachmentProjection {
        seal: &|_| "sealed".into(),
        cache_key: &|_| "cache-key".into(),
    };
    let message = |role: &str, delivery_id: Option<&str>| {
        let mut value = serde_json::json!({
            "message_id": format!("m-{role}"),
            "role": role,
            "authored_at_unix_ms": 1,
            "text": "fixture",
        });
        if let Some(delivery_id) = delivery_id {
            value["delivery_id"] = serde_json::Value::String(delivery_id.to_owned());
        }
        serde_json::from_value::<crate::HistoryMessage>(value).expect("history message")
    };

    // A user message carries its submission identity into the proto field.
    let user = history_change(message("user", Some("d1")), &projection)
        .message
        .expect("user message");
    assert_eq!(user.role, whalerein_proto::MessageRole::User as i32);
    assert_eq!(
        user.delivery_id, "d1",
        "a user message's RFC v1 delivery_id must reach ConversationMessage"
    );

    // Missing/empty delivery_id stays the empty string.
    for delivery_id in [None, Some("")] {
        let user = history_change(message("user", delivery_id), &projection)
            .message
            .expect("user message");
        assert_eq!(user.delivery_id, "");
    }

    // Non-user roles never project delivery identity, even if the wire message
    // carried one: Core consumes delivery_id only for user rows.
    for role in ["assistant", "tool", "notice"] {
        let change = history_change(message(role, Some("non-user-delivery")), &projection)
            .message
            .expect("non-user message");
        assert_ne!(change.role, whalerein_proto::MessageRole::User as i32);
        assert_eq!(
            change.delivery_id, "",
            "{role} rows must not carry a delivery identity"
        );
    }
}

#[test]
fn event_batch_preserves_delivery_id_for_user_messages() {
    let projection = super::AttachmentProjection {
        seal: &|_| "sealed".into(),
        cache_key: &|_| "cache-key".into(),
    };
    let parse = |value: serde_json::Value| {
        serde_json::from_value::<crate::HistoryMessage>(value).expect("history message")
    };
    let messages = vec![
        parse(serde_json::json!({
            "message_id": "m-user",
            "role": "user",
            "authored_at_unix_ms": 1,
            "text": "submitted",
            "delivery_id": "d1",
        })),
        parse(serde_json::json!({
            "message_id": "m-assistant",
            "role": "assistant",
            "authored_at_unix_ms": 2,
            "text": "answer",
            "origin_attempt": "attempt-1",
            "delivery_id": "a1",
        })),
        parse(serde_json::json!({
            "message_id": "m-missing",
            "role": "user",
            "authored_at_unix_ms": 3,
            "text": "no delivery",
        })),
    ];
    let batch = super::event_batch(
        None,
        messages,
        &crate::HistoryCursor("cursor-to".into()),
        "live-epoch",
        &projection,
    );
    assert_eq!(batch.from_cursor, "history-start");
    assert_eq!(batch.to_cursor, "cursor-to");
    assert_eq!(batch.changes.len(), 3);
    let user = batch.changes[0].message.as_ref().expect("user message");
    assert_eq!(user.delivery_id, "d1");
    let assistant = batch.changes[1]
        .message
        .as_ref()
        .expect("assistant message");
    assert_eq!(
        assistant.delivery_id, "",
        "assistant rows stay empty even when the wire carries delivery_id"
    );
    assert_eq!(
        batch.changes[1]
            .origin
            .as_ref()
            .map(|origin| origin.attempt_id.as_str()),
        Some("attempt-1"),
        "delivery projection must not disturb the origin-attempt mapping"
    );
    let missing = batch.changes[2].message.as_ref().expect("missing");
    assert_eq!(missing.delivery_id, "");
}

#[test]
fn sibling_attachment_blocks_get_distinct_positional_ids() {
    // Two images committed in one message previously shared the literal
    // `attachment` block id, so a shell that keys rows by id collapsed them.
    let message = crate::HistoryMessage {
        origin_attempt: None,
        authored_at_unix_ms: 1,
        message_id: "m".into(),
        delivery_id: None,
        role: "user".into(),
        text: String::new(),
        blocks: (0..3)
            .map(|index| {
                crate::HistoryBlock::Attachment(crate::AttachmentContent {
                    media_type: "image/png".into(),
                    name: format!("p{index}.png"),
                    size: index + 1,
                    available: true,
                    native: Some(crate::NativeAttachmentRef {
                        attachment_id: format!("sha256:{index}"),
                        media_type: "image/png".into(),
                        width: Some(4 + index as u32),
                        height: Some(3),
                        bytes: Some(index + 1),
                        name: None,
                    }),
                })
            })
            .collect(),
    };
    let projection = super::AttachmentProjection {
        seal: &|native| format!("ref:{}", native.attachment_id),
        cache_key: &|native| format!("key:{}", native.attachment_id),
    };
    let blocks = super::history_blocks(message.text, message.blocks, &projection);
    let ids = blocks
        .iter()
        .map(|block| block.block_id.as_str())
        .collect::<Vec<_>>();
    assert_eq!(ids, ["attachment-0", "attachment-1", "attachment-2"]);
    let Some(whalerein_proto::content_block::Content::Attachment(second)) = &blocks[1].content
    else {
        panic!("attachment block");
    };
    assert_eq!(second.width, 5);
    assert_eq!(second.height, 3);
    assert_eq!(second.cache_key, "key:sha256:1");
}

#[tokio::test]
async fn attachment_queries_require_a_session_key() {
    let (_hub, router, _device) = fixture().await;
    let device = DeviceId::parse(PHONE).unwrap();
    assert!(router
        .attachment_open(
            &device,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: None,
                attachment_ref: "x".into()
            }
        )
        .await
        .is_err());
}

#[test]
fn live_updates_map_to_typed_proto_payloads() {
    use whalerein_proto::live_frame::Payload;
    let (_, started) = super::live_frame_parts(crate::LiveUpdate::Started { turn: 1, step: 2 });
    assert!(matches!(started, Payload::Started(_)));
    let (block, delta) = super::live_frame_parts(crate::LiveUpdate::Delta {
        block_id: "reasoning-0".into(),
        kind: crate::LiveBlockKind::Reasoning,
        text: "think".into(),
    });
    assert_eq!(block, "reasoning-0");
    let Payload::Delta(delta) = delta else {
        panic!("delta")
    };
    assert_eq!(delta.kind, whalerein_proto::BlockKind::Reasoning as i32);
    assert_eq!(delta.text, "think");
    let (_, reset) = super::live_frame_parts(crate::LiveUpdate::Reset {
        block_id: "text-0".into(),
        kind: crate::LiveBlockKind::Text,
        text: "full".into(),
    });
    assert!(matches!(reset, Payload::Reset(_)));
    let (_, ended) = super::live_frame_parts(crate::LiveUpdate::Ended {
        committed: false,
        committed_seq: None,
    });
    let Payload::Ended(ended) = ended else {
        panic!("ended")
    };
    assert_eq!(
        ended.outcome,
        whalerein_proto::AttemptOutcome::Abandoned as i32
    );
}

#[test]
fn send_validates_attachment_bounds_and_shapes() {
    use request_payload::Payload;
    let image = |media_type: &str| whalerein_proto::ImageInput {
        media_type: media_type.into(),
        name: "a.png".into(),
        data: vec![1],
    };
    let send = |images: Vec<whalerein_proto::ImageInput>| {
        Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            images,
            ..Default::default()
        })
    };

    // Five images is the new per-prompt bound; six is over it.
    assert!(super::map_operation(send((0..5).map(|_| image("image/png")).collect())).is_ok());
    assert!(super::map_operation(send((0..6).map(|_| image("image/png")).collect())).is_err());
    assert!(super::map_operation(send(vec![image("text/plain")])).is_err());

    // Inline files: four parts and 4 MiB total, decoded.
    let inline = |data: Vec<u8>| whalerein_proto::FileInput {
        media_type: "text/plain".into(),
        name: "notes.txt".into(),
        data,
    };
    let inline_send = |files: Vec<whalerein_proto::FileInput>| {
        Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            inline_files: files,
            ..Default::default()
        })
    };
    assert!(super::map_operation(inline_send(vec![inline(b"a".to_vec())])).is_ok());
    assert!(
        super::map_operation(inline_send((0..5).map(|_| inline(b"a".to_vec())).collect())).is_err()
    );
    assert!(super::map_operation(inline_send(vec![inline(vec![])])).is_err());
    assert!(super::map_operation(inline_send(vec![inline(vec![
        0u8;
        (super::MAX_INLINE_BYTES + 1)
            as usize
    ])]))
    .is_err());

    // Uploaded files: five parts, each object sealed with a 32-byte key and a
    // 12-byte nonce, and a declared plaintext within the 15 MiB bound.
    let uploaded = |plaintext_bytes: u64| whalerein_proto::UploadedFileRef {
        object: Some(whalerein_proto::AttachmentObject {
            object: Some(whalerein_proto::PayloadReference {
                object_id: "object".into(),
                ciphertext_bytes: 64,
                ..Default::default()
            }),
            key: vec![1u8; 32],
            nonce: vec![2u8; 12],
            plaintext_sha256: vec![3u8; 32],
            plaintext_bytes,
        }),
        media_type: "application/pdf".into(),
        name: "doc.pdf".into(),
    };
    let uploaded_send = |files: Vec<whalerein_proto::UploadedFileRef>| {
        Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            uploaded_files: files,
            ..Default::default()
        })
    };
    assert!(super::map_operation(uploaded_send(vec![uploaded(1)])).is_ok());
    assert!(super::map_operation(uploaded_send((0..6).map(|_| uploaded(1)).collect())).is_err());
    assert!(super::map_operation(uploaded_send(vec![uploaded(
        super::MAX_UPLOADED_PLAINTEXT_BYTES + 1
    )]))
    .is_err());
    let mut missing_object = uploaded(1);
    missing_object.object = None;
    assert!(super::map_operation(uploaded_send(vec![missing_object])).is_err());
    let mut bad_key = uploaded(1);
    bad_key.object.as_mut().unwrap().key = vec![1u8; 31];
    assert!(super::map_operation(uploaded_send(vec![bad_key])).is_err());

    // Remote references: twenty parts, non-empty canonical paths and a known
    // entry kind.
    let reference = |path: &str, kind: i32| whalerein_proto::RemoteFileRef {
        path: path.into(),
        kind,
    };
    let ref_send = |refs: Vec<whalerein_proto::RemoteFileRef>| {
        Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            remote_refs: refs,
            ..Default::default()
        })
    };
    assert!(super::map_operation(ref_send(vec![reference(
        "/tmp/a.txt",
        whalerein_proto::RemoteEntryKind::File as i32
    )]))
    .is_ok());
    assert!(super::map_operation(ref_send(
        (0..21)
            .map(|index| reference(
                &format!("/tmp/{index}.txt"),
                whalerein_proto::RemoteEntryKind::File as i32
            ))
            .collect()
    ))
    .is_err());
    assert!(super::map_operation(ref_send(vec![reference(
        "",
        whalerein_proto::RemoteEntryKind::File as i32
    )]))
    .is_err());
    assert!(super::map_operation(ref_send(vec![reference(
        "/tmp/a.txt",
        whalerein_proto::RemoteEntryKind::Unspecified as i32
    )]))
    .is_err());
}

#[tokio::test]
async fn exact_history_returns_one_matching_message_or_not_found() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [{
                "message_id": "m1",
                "role": "user",
                "text": "hello",
                "blocks": []
            }],
            "next_cursor": null,
            "complete": true
        })),
    };
    assert!(router
        .history_response(
            &receipt,
            "device",
            &whalerein_proto::HistoryRead {
                max_messages: 10,
                exact: Some(whalerein_proto::CommittedMessageRef {
                    message_id: "m1".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .is_ok());
    assert!(router
        .history_response(
            &receipt,
            "device",
            &whalerein_proto::HistoryRead {
                max_messages: 10,
                exact: Some(whalerein_proto::CommittedMessageRef {
                    message_id: "missing".into(),
                    ..Default::default()
                }),
                ..Default::default()
            },
        )
        .is_err());
}

#[test]
fn exact_history_request_maps_the_message_id() {
    use request_payload::Payload;
    let (_, _, payload) =
        super::map_operation(Payload::ReadHistory(whalerein_proto::HistoryRead {
            session_id: "0".repeat(32),
            exact: Some(whalerein_proto::CommittedMessageRef {
                message_id: "m1".into(),
                ..Default::default()
            }),
            ..Default::default()
        }))
        .unwrap();
    assert!(matches!(
        payload,
        crate::OperationPayload::ReadHistory {
            exact: Some(id),
            limit: 100,
            ..
        } if id == "m1"
    ));
}

#[tokio::test]
async fn revoking_the_queue_commands_grant_cancels_pending_dispatch() {
    let (hub, router, mut device) = fixture().await;
    let held = crate::Gate::new();
    let source = crate::synthetic::SyntheticInstanceSpec::new(
        "held-queue",
        "Queue fixture",
        "held-queue",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_execute_gate(held.clone())
    .with_session(crate::synthetic::session(
        "native", "Session", true, true, None,
    ));
    let adapter = Arc::new(SyntheticAdapter::new(vec![source]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("held-queue").unwrap())
        .await
        .unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session =
        crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
    let owner = DeviceId::parse(PHONE).unwrap();
    let other = hub
        .admit_cloud_device(
            &DeviceId::parse("other-queue-device").unwrap(),
            crate::PublicKeyRef::from_public_key(&Device::new().public),
            Rights::FULL,
        )
        .unwrap();
    let command = "held-queue-removal";
    let operation = crate::RoutedOperation {
        operation_id: command.into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(session),
        kind: crate::OperationKind::QueueRemove,
        payload: crate::OperationPayload::QueueRemove {
            item: "occurrence".into(),
        },
        deadline_ms: 30_000,
    };
    let descriptor = hub.authority().unwrap();
    let journal = || {
        hub.store()
            .journal_entry(descriptor.authority.as_str(), &device.grant_id, command)
            .unwrap()
            .unwrap()
            .state
    };
    let dispatch = hub.dispatch(&owner, operation);
    let revoke = async {
        held.wait_entered().await;
        assert!(hub.revoke_grant(&other.grant_id, "fixture").unwrap());
        tokio::task::yield_now().await;
        assert_eq!(journal(), crate::store::JournalState::Admitted);
        assert!(hub.revoke_grant(&device.grant_id, "fixture").unwrap());
    };
    let (receipt, ()) = tokio::time::timeout(Duration::from_secs(5), async {
        tokio::join!(dispatch, revoke)
    })
    .await
    .unwrap();
    assert_eq!(receipt.unwrap().state, crate::ReceiptState::Unknown);
    assert_eq!(journal(), crate::store::JournalState::Unknown);
    assert_eq!(adapter.execute_count("held-queue"), 0);
}

#[tokio::test]
async fn queue_response_carries_blocks_placement_and_actions() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session.clone()),
        detail: None,
        result: Some(serde_json::json!({
            "available": true,
            "running": true,
            "entries": [{
                "native_id": "item-1",
                "delivery_id": "source-receipt",
                "position": 0,
                "text": "hello",
                "placement": "queued",
                "actions": ["edit", "remove", "promote"],
                "blocks": [
                    {"type": "text", "text": "hello"},
                    {"type": "attachment", "media_type": "image/png", "name": "a.png",
                     "size": 3, "available": true,
                     "native": {"attachment_id": "private", "media_type": "image/png"}}
                ]
            }]
        })),
    };
    let response = router
        .queue_response(&receipt, "device", Some(&session))
        .unwrap();
    let response_payload::Payload::PendingQueue(queue) = response.payload.unwrap() else {
        panic!("queue");
    };
    assert!(queue.available);
    assert!(queue.running);
    assert_eq!(queue.items.len(), 1);
    assert_eq!(queue.items[0].item_id, "item-1");
    assert_eq!(queue.items[0].delivery_id, "source-receipt");
    assert_eq!(
        queue.items[0].placement,
        whalerein_proto::QueuePlacement::Queued as i32
    );
    assert_eq!(queue.items[0].actions.len(), 3);
    assert_eq!(queue.items[0].blocks.len(), 2);
    let whalerein_proto::content_block::Content::Attachment(attachment) =
        queue.items[0].blocks[1].content.as_ref().unwrap()
    else {
        panic!("attachment");
    };
    assert!(!attachment.attachment_ref.is_empty());
    assert!(!attachment.attachment_ref.contains("private"));
}

#[test]
fn queue_requests_map_to_host_queue_operations() {
    use request_payload::Payload;
    let (kind, _, payload) = super::map_operation(Payload::ReadPendingQueue(
        whalerein_proto::ReadPendingQueue {
            session_id: "0".repeat(32),
        },
    ))
    .unwrap();
    assert_eq!(kind, crate::OperationKind::QueueList);
    assert_eq!(payload, crate::OperationPayload::QueueList);

    for (action, expected) in [
        (
            whalerein_proto::QueueAction::Edit,
            crate::OperationKind::QueueEdit,
        ),
        (
            whalerein_proto::QueueAction::Remove,
            crate::OperationKind::QueueRemove,
        ),
        (
            whalerein_proto::QueueAction::Promote,
            crate::OperationKind::QueuePromote,
        ),
    ] {
        let (kind, _, payload) = super::map_operation(Payload::UpdatePendingQueue(
            whalerein_proto::UpdatePendingQueue {
                session_id: "0".repeat(32),
                item_id: "item-1".into(),
                action: action as i32,
                text: "updated".into(),
            },
        ))
        .unwrap();
        assert_eq!(kind, expected);
        match (action, payload) {
            (
                whalerein_proto::QueueAction::Edit,
                crate::OperationPayload::QueueEdit { item, text },
            ) => {
                assert_eq!(item, "item-1");
                assert_eq!(text, "updated");
            }
            (
                whalerein_proto::QueueAction::Remove,
                crate::OperationPayload::QueueRemove { item },
            ) => assert_eq!(item, "item-1"),
            (
                whalerein_proto::QueueAction::Promote,
                crate::OperationPayload::QueuePromote { item },
            ) => assert_eq!(item, "item-1"),
            _ => panic!("unexpected queue payload"),
        }
    }
}

#[tokio::test]
async fn queue_response_rejects_missing_and_invalid_results() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let missing = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session.clone()),
        detail: None,
        result: None,
    };
    assert!(router
        .queue_response(&missing, "device", Some(&session))
        .is_err());
    let invalid = crate::OperationReceipt {
        result: Some(serde_json::json!({"not": "a list"})),
        ..missing
    };
    assert!(router
        .queue_response(&invalid, "device", Some(&session))
        .is_err());
}

#[tokio::test]
async fn queue_response_accepts_an_empty_queue() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session.clone()),
        detail: None,
        result: Some(serde_json::json!({
            "available": false,
            "running": false,
            "entries": []
        })),
    };
    let response = router
        .queue_response(&receipt, "device", Some(&session))
        .unwrap();
    let response_payload::Payload::PendingQueue(queue) = response.payload.unwrap() else {
        panic!("queue");
    };
    assert!(!queue.available);
    assert!(queue.items.is_empty());
}

#[test]
fn invalid_queue_arguments_are_typed() {
    use request_payload::Payload;
    assert!(super::map_operation(Payload::ReadPendingQueue(
        whalerein_proto::ReadPendingQueue {
            session_id: "bad".into(),
        },
    ))
    .is_err());
    assert!(super::map_operation(Payload::UpdatePendingQueue(
        whalerein_proto::UpdatePendingQueue {
            session_id: "0".repeat(32),
            item_id: "item-1".into(),
            action: whalerein_proto::QueueAction::Unspecified as i32,
            text: String::new(),
        },
    ))
    .is_err());
}

#[test]
fn explicit_delivery_modes_survive_wire_mapping() {
    use whalerein_proto::DeliveryMode as WireMode;

    let map = |mode| {
        super::map_operation(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: "01".repeat(16),
                delivery_mode: mode,
                text: "fixture".into(),
                ..Default::default()
            },
        ))
    };
    for (wire, expected) in [
        (WireMode::StartIfIdle, crate::DeliveryMode::StartIfIdle),
        (WireMode::Steer, crate::DeliveryMode::Steer),
        (
            WireMode::EnqueueAfterRun,
            crate::DeliveryMode::EnqueueAfterRun,
        ),
        (WireMode::Unspecified, crate::DeliveryMode::EnqueueAfterRun),
    ] {
        assert!(matches!(
            map(wire as i32).unwrap().2,
            crate::OperationPayload::Deliver { mode, .. } if mode == expected
        ));
    }
    assert_eq!(map(-1).unwrap_err().0, ErrorCode::InvalidArgument);
}

#[test]
fn delivery_modes_follow_the_native_queue_surface() {
    let with_queue = super::source_capabilities(&["send".into(), "queue_list".into()]);
    assert_eq!(with_queue.delivery_modes.len(), 3);
    let without_queue = super::source_capabilities(&["send".into()]);
    assert_eq!(
        without_queue.delivery_modes,
        vec![whalerein_proto::DeliveryMode::StartIfIdle as i32]
    );
}

#[test]
fn read_only_source_advertises_history_without_any_delivery_modes() {
    let read_only = source_capabilities(&["read_history".into(), "queue_list".into()]);
    assert!(read_only.history);
    assert!(read_only.delivery_modes.is_empty());
}

#[test]
fn source_capabilities_project_queue_actions() {
    let capabilities = super::source_capabilities(&[
        "queue_list".into(),
        "queue_edit".into(),
        "queue_remove".into(),
        "queue_promote".into(),
    ]);
    assert!(capabilities.pending_queue_read);
    assert!(capabilities.pending_queue_edit);
    assert!(capabilities.pending_queue_remove);
    assert!(capabilities.pending_queue_steer);
}

#[test]
fn source_capabilities_project_history_followup_and_question_facets() {
    let full = super::source_capabilities(&[
        "read_history".into(),
        "history_exact".into(),
        "send".into(),
        "queue_list".into(),
        "questions_read".into(),
        "answer_question".into(),
        "questions_answer_continued".into(),
    ]);
    assert!(full.history_page);
    assert!(full.history_exact);
    assert!(full.send_followup);
    assert!(full.questions_read);
    assert!(full.questions_answer_open);
    assert!(full.questions_answer_continued);

    let codex_like = super::source_capabilities(&[
        "read_history".into(),
        "send".into(),
        "questions_read".into(),
        "answer_question".into(),
    ]);
    assert!(codex_like.history_page);
    assert!(!codex_like.history_exact);
    assert!(!codex_like.send_followup);
    assert!(codex_like.questions_read);
    assert!(codex_like.questions_answer_open);
    assert!(!codex_like.questions_answer_continued);

    let reply_based = super::source_capabilities(&["read_message_reply".into()]);
    assert!(reply_based.history_exact);
    assert!(!reply_based.history_page);
    assert!(!reply_based.questions_read);

    let features = crate::SourceFeatures {
        live_text: true,
        live_reasoning: false,
        tool_activity: true,
        conversation_notices: false,
        attachments: false,
        history_exact: true,
        questions_read: true,
        questions_answer_continued: true,
    };
    let names = features.names();
    assert!(names.contains(&"history_exact"));
    assert!(names.contains(&"questions_read"));
    assert!(names.contains(&"questions_answer_continued"));
}

#[tokio::test]
async fn queue_response_covers_every_placement_and_action() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session.clone()),
        detail: None,
        result: Some(serde_json::json!({
            "available": true,
            "running": false,
            "entries": [
            {
                "native_id": "a", "position": 0, "text": "a",
                "placement": "steering", "actions": ["remove"], "blocks": []
            },
            {
                "native_id": "b", "position": 1, "text": "b",
                "placement": "context", "actions": ["promote"], "blocks": []
            },
            {
                "native_id": "c", "position": 2, "text": "c",
                "placement": "unspecified", "actions": [], "blocks": []
            }
            ]
        })),
    };
    let response = router.queue_response(&receipt, "device", None).unwrap();
    let response_payload::Payload::PendingQueue(queue) = response.payload.unwrap() else {
        panic!("queue");
    };
    assert_eq!(queue.items.len(), 3);
    assert_eq!(
        queue.items[0].placement,
        whalerein_proto::QueuePlacement::Steering as i32
    );
    assert_eq!(
        queue.items[1].placement,
        whalerein_proto::QueuePlacement::Context as i32
    );
    assert_eq!(
        queue.items[2].placement,
        whalerein_proto::QueuePlacement::Unspecified as i32
    );
    assert_eq!(
        queue.items[1].actions,
        vec![whalerein_proto::QueueAction::Promote as i32]
    );
}

#[tokio::test]
async fn history_attachments_are_rewritten_to_opaque_tokens() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [{
                "message_id": "m1",
                "role": "user",
                "text": "look",
                "blocks": [{
                    "type": "attachment",
                    "media_type": "image/png",
                    "name": "a.png",
                    "size": 3,
                    "available": true,
                    "native": {
                        "attachment_id": "private",
                        "media_type": "image/png"
                    }
                }]
            }],
            "next_cursor": null,
            "complete": true
        })),
    };
    let response = router
        .history_response(
            &receipt,
            "device",
            &whalerein_proto::HistoryRead {
                snapshot: true,
                max_messages: 10,
                max_bytes: 0,
                ..Default::default()
            },
        )
        .unwrap();
    let response_payload::Payload::HistoryPage(page) = response.payload.unwrap() else {
        panic!("history");
    };
    let batch = page.batch.unwrap();
    let block = &batch.changes[0].message.as_ref().unwrap().blocks[0];
    let whalerein_proto::content_block::Content::Attachment(attachment) =
        block.content.as_ref().unwrap()
    else {
        panic!("attachment");
    };
    assert_ne!(attachment.attachment_ref, "{\"attachmentId\":\"private\"}");
    assert!(!attachment.attachment_ref.is_empty());
    assert!(!attachment.attachment_ref.contains("private"));
}

#[tokio::test]
async fn an_adapter_history_page_cannot_exceed_the_requested_message_bound() {
    // `HistoryRead.max_messages` is a Core security bound
    // (`normalize_page` rejects a bigger page with a security error), so an
    // adapter page must never be trusted to respect it: the Host fails the read
    // explicitly with `payload_too_large` instead of forwarding an over-bound
    // page that the client would have to reject.
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-bound",
            "reg-bound",
            "reg-bound",
            crate::StoreKind::Isolated,
        )
        .with_history(vec![
            crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m1".into(),
                delivery_id: None,
                role: "user".into(),
                text: "one".into(),
                blocks: Vec::new(),
            },
            crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m2".into(),
                delivery_id: None,
                role: "assistant".into(),
                text: "two".into(),
                blocks: Vec::new(),
            },
            crate::HistoryMessage {
                origin_attempt: None,
                authored_at_unix_ms: 0,
                message_id: "m3".into(),
                delivery_id: None,
                role: "assistant".into(),
                text: "three".into(),
                blocks: Vec::new(),
            },
        ])
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-bound").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-bound-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(instance.public_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let result = query_host(
        &router,
        &mut device,
        "q-bound-history",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: sessions.sessions[0].session_id.clone(),
                    max_messages: 1,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::PayloadTooLarge as i32,
        "an over-bound adapter page must fail explicitly, got {result:?}"
    );
}

#[tokio::test]
async fn an_unprovable_forward_history_range_requires_a_snapshot() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session_id = only_session(&router, &mut device).await;
    let result = query_host(
        &router,
        &mut device,
        "forward-gap",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id,
                    after_cursor: "seq:8".into(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::SnapshotRequired as i32
    );
}

#[tokio::test]
async fn history_response_keeps_source_cut_separate_from_page_token() {
    let (_hub, router, _device) = fixture().await;
    let mut receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(crate::PublicSessionId::generate()),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [],
            "head_cursor": "seq:12",
            "next_cursor": "older",
            "complete": false
        })),
    };
    let mut read = whalerein_proto::HistoryRead {
        snapshot: true,
        ..Default::default()
    };
    let page = |receipt: &crate::OperationReceipt, read: &whalerein_proto::HistoryRead| {
        let response = router.history_response(receipt, "device", read).unwrap();
        let response_payload::Payload::HistoryPage(page) = response.payload.unwrap() else {
            panic!("history");
        };
        page
    };
    let first = page(&receipt, &read);
    assert_eq!(first.cut_cursor, "seq:12");
    assert_eq!(first.continuation, "older");
    assert_eq!(first.batch.unwrap().to_cursor, "older");
    let reverse = page(
        &receipt,
        &whalerein_proto::HistoryRead {
            page: Some(Default::default()),
            cut_cursor: "seq:12".into(),
            ..Default::default()
        },
    );
    let interval = reverse.batch.unwrap();
    assert_eq!(reverse.cut_cursor, "seq:12");
    assert_eq!(interval.to_cursor, "seq:12");
    assert_eq!(interval.from_cursor, "older");

    read.after_cursor = first.continuation;
    receipt.result = Some(serde_json::json!({
        "messages": [],
        "head_cursor": "seq:12",
        "next_cursor": null,
        "complete": true
    }));
    let last = page(&receipt, &read);
    assert_eq!(last.cut_cursor, first.cut_cursor);
    assert!(last.continuation.is_empty());
    let batch = last.batch.unwrap();
    assert_eq!(batch.from_cursor, "older");
    assert_eq!(batch.to_cursor, "seq:12");

    // A requested watch cut that is not attested (even when head_cursor is None)
    // must fail with SnapshotRequired rather than returning a mismatched cut.
    let unattested = crate::OperationReceipt {
        operation_id: "op-unattested".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: receipt.session.clone(),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [{
                "message_id": "m1",
                "role": "user",
                "text": "hi",
                "blocks": [{"type": "text", "text": "hi"}]
            }],
            "head_cursor": null,
            "next_cursor": null,
            "complete": true
        })),
    };
    let mismatch = router
        .history_response(
            &unattested,
            "device",
            &whalerein_proto::HistoryRead {
                page: Some(Default::default()),
                cut_cursor: "history-start".into(),
                ..Default::default()
            },
        )
        .unwrap_err();
    assert_eq!(mismatch.0, whalerein_proto::ErrorCode::SnapshotRequired);
}

#[tokio::test]
async fn history_response_projects_user_delivery_id_from_source_messages() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op-delivery".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [
                {
                    "message_id": "m-user",
                    "role": "user",
                    "text": "submitted",
                    "delivery_id": "d1",
                    "blocks": [{"type": "text", "text": "submitted"}]
                },
                {
                    "message_id": "m-assistant",
                    "role": "assistant",
                    "text": "answer",
                    "delivery_id": "a1",
                    "blocks": [{"type": "text", "text": "answer"}]
                },
                {
                    "message_id": "m-plain",
                    "role": "user",
                    "text": "no identity",
                    "blocks": [{"type": "text", "text": "no identity"}]
                }
            ],
            "next_cursor": null,
            "complete": true
        })),
    };
    let response = router
        .history_response(
            &receipt,
            "device",
            &whalerein_proto::HistoryRead {
                snapshot: true,
                ..Default::default()
            },
        )
        .expect("history response");
    let response_payload::Payload::HistoryPage(page) = response.payload.unwrap() else {
        panic!("history");
    };
    let batch = page.batch.expect("batch");
    assert_eq!(batch.changes.len(), 3);
    let delivery = |index: usize| {
        batch.changes[index]
            .message
            .as_ref()
            .expect("message")
            .delivery_id
            .clone()
    };
    assert_eq!(
        delivery(0),
        "d1",
        "a committed user message's delivery_id must reach the proto history page"
    );
    assert_eq!(
        delivery(1),
        "",
        "assistant rows keep an empty delivery_id even when the source carries one"
    );
    assert_eq!(delivery(2), "", "missing delivery_id projects empty");
}

#[tokio::test]
async fn history_response_honors_the_byte_budget() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [{
                "message_id": "m1",
                "role": "assistant",
                "text": "x".repeat(4096),
                "blocks": [{"type": "text", "text": "x".repeat(4096)}]
            }],
            "next_cursor": null,
            "complete": true
        })),
    };
    let response = router
        .history_response(
            &receipt,
            "device",
            &whalerein_proto::HistoryRead {
                snapshot: true,
                max_messages: 10,
                max_bytes: 128,
                ..Default::default()
            },
        )
        .unwrap();
    let response_payload::Payload::HistoryPage(page) = response.payload.unwrap() else {
        panic!("history");
    };
    let batch = page.batch.unwrap();
    assert!(batch.encoded_len() <= 128);
    let blocks = &batch.changes[0].message.as_ref().unwrap().blocks;
    assert!(blocks.iter().any(|block| {
        matches!(
            block.content.as_ref(),
            Some(whalerein_proto::content_block::Content::Text(text))
                if text.text == "Content truncated to the history page budget"
        )
    }));
}

#[test]
fn history_byte_fit_handles_missing_batches_and_multiple_blocks() {
    let mut empty = whalerein_proto::HistoryPage::default();
    super::fit_history_page(&mut empty, 1);
    assert!(empty.batch.is_none());

    let mut page = whalerein_proto::HistoryPage {
        batch: Some(whalerein_proto::HistoryBatch {
            from_cursor: "a".into(),
            to_cursor: "b".into(),
            batch_id: "batch".into(),
            projection_id: "view".into(),
            changes: vec![whalerein_proto::MessageUpsert {
                message: Some(whalerein_proto::ConversationMessage {
                    message_id: "m".into(),
                    role: whalerein_proto::MessageRole::Assistant as i32,
                    blocks: vec![
                        whalerein_proto::ContentBlock {
                            block_id: "one".into(),
                            content: Some(whalerein_proto::content_block::Content::Text(
                                whalerein_proto::TextContent {
                                    text: "x".repeat(2048),
                                },
                            )),
                        },
                        whalerein_proto::ContentBlock {
                            block_id: "two".into(),
                            content: Some(whalerein_proto::content_block::Content::Text(
                                whalerein_proto::TextContent {
                                    text: "y".repeat(2048),
                                },
                            )),
                        },
                    ],
                    ..Default::default()
                }),
                origin: None,
            }],
        }),
        ..Default::default()
    };
    super::fit_history_page(&mut page, 64);
    let batch = page.batch.unwrap();
    assert!(
        batch.changes.is_empty()
            || batch.encoded_len() <= 64
            || batch.changes[0]
                .message
                .as_ref()
                .is_some_and(|message| message.blocks.len() <= 1)
    );
}

#[test]
fn fit_history_page_measures_full_page_and_respects_page_budget() {
    let mut page = whalerein_proto::HistoryPage {
        session: Some(whalerein_proto::SessionKey {
            host_id: "host-local-1234567890".into(),
            session_id: "session-1234567890abcdef".into(),
        }),
        cut_cursor: "seq:999999999999999999999999999999".into(),
        continuation: "cursor:999999999999999999999999999999".into(),
        projection_id: "projection-v1".into(),
        batch: Some(whalerein_proto::HistoryBatch {
            from_cursor: "a".into(),
            to_cursor: "b".into(),
            batch_id: "batch".into(),
            projection_id: "view".into(),
            changes: vec![whalerein_proto::MessageUpsert {
                message: Some(whalerein_proto::ConversationMessage {
                    message_id: "m".into(),
                    role: whalerein_proto::MessageRole::Assistant as i32,
                    blocks: vec![
                        whalerein_proto::ContentBlock {
                            block_id: "one".into(),
                            content: Some(whalerein_proto::content_block::Content::Text(
                                whalerein_proto::TextContent {
                                    text: "x".repeat(40),
                                },
                            )),
                        },
                        whalerein_proto::ContentBlock {
                            block_id: "two".into(),
                            content: Some(whalerein_proto::content_block::Content::Text(
                                whalerein_proto::TextContent {
                                    text: "y".repeat(40),
                                },
                            )),
                        },
                    ],
                    ..Default::default()
                }),
                origin: None,
            }],
        }),
        ..Default::default()
    };
    let batch_len = page.batch.as_ref().unwrap().encoded_len();
    let full_len = page.encoded_len();
    assert!(batch_len < full_len);
    // Pick a budget strictly between batch.encoded_len() and page.encoded_len().
    // Because the batch itself fits within max_bytes, fit_history_page must not
    // append a false truncation marker onto the untruncated message.
    let max_bytes = batch_len + (full_len - batch_len) / 2;
    let too_large = super::fit_history_page(&mut page, max_bytes);
    assert!(!too_large);
    let blocks = &page.batch.as_ref().unwrap().changes[0]
        .message
        .as_ref()
        .unwrap()
        .blocks;
    assert!(
        blocks.iter().all(|b| b.block_id != "truncated"),
        "fit_history_page must not append a false truncation marker when batch fits"
    );
    assert_eq!(blocks.len(), 2);
}

fn fit_text_change(
    id: &str,
    role: whalerein_proto::MessageRole,
    text: &str,
) -> whalerein_proto::MessageUpsert {
    whalerein_proto::MessageUpsert {
        message: Some(whalerein_proto::ConversationMessage {
            message_id: id.into(),
            role: role as i32,
            blocks: vec![whalerein_proto::ContentBlock {
                block_id: format!("text-{id}"),
                content: Some(whalerein_proto::content_block::Content::Text(
                    whalerein_proto::TextContent { text: text.into() },
                )),
            }],
            ..Default::default()
        }),
        origin: None,
    }
}

fn fit_tool_change(id: &str, output: &str) -> whalerein_proto::MessageUpsert {
    whalerein_proto::MessageUpsert {
        message: Some(whalerein_proto::ConversationMessage {
            message_id: id.into(),
            role: whalerein_proto::MessageRole::Tool as i32,
            blocks: vec![whalerein_proto::ContentBlock {
                block_id: id.into(),
                content: Some(whalerein_proto::content_block::Content::ToolActivity(
                    whalerein_proto::ToolActivity {
                        call_id: id.into(),
                        stages: vec![
                            whalerein_proto::ToolStage::Execution as i32,
                            whalerein_proto::ToolStage::Settlement as i32,
                        ],
                        name: "commandExecution".into(),
                        summary: Some("cat build.log".into()),
                        result: vec![whalerein_proto::ToolResultPart {
                            content: Some(whalerein_proto::tool_result_part::Content::Text(
                                whalerein_proto::TextContent {
                                    text: output.into(),
                                },
                            )),
                        }],
                        outcome: whalerein_proto::ToolOutcome::Succeeded as i32,
                        ..Default::default()
                    },
                )),
            }],
            ..Default::default()
        }),
        origin: None,
    }
}

fn fit_page(changes: Vec<whalerein_proto::MessageUpsert>) -> whalerein_proto::HistoryPage {
    whalerein_proto::HistoryPage {
        batch: Some(whalerein_proto::HistoryBatch {
            from_cursor: "older".into(),
            to_cursor: "head".into(),
            batch_id: "batch".into(),
            projection_id: "view".into(),
            changes,
        }),
        cut_cursor: "head".into(),
        continuation: "older".into(),
        projection_id: "view".into(),
        ..Default::default()
    }
}

fn fit_message<'a>(
    page: &'a whalerein_proto::HistoryPage,
    id: &str,
) -> &'a whalerein_proto::ConversationMessage {
    page.batch
        .as_ref()
        .expect("batch")
        .changes
        .iter()
        .filter_map(|change| change.message.as_ref())
        .find(|message| message.message_id == id)
        .unwrap_or_else(|| panic!("message {id} missing"))
}

fn fit_texts(message: &whalerein_proto::ConversationMessage) -> Vec<String> {
    message
        .blocks
        .iter()
        .filter_map(|block| match block.content.as_ref()? {
            whalerein_proto::content_block::Content::Text(text) => Some(text.text.clone()),
            _ => None,
        })
        .collect()
}

fn fit_tool_outputs(message: &whalerein_proto::ConversationMessage) -> Vec<String> {
    message
        .blocks
        .iter()
        .filter_map(|block| match block.content.as_ref()? {
            whalerein_proto::content_block::Content::ToolActivity(activity) => Some(
                activity
                    .result
                    .iter()
                    .filter_map(|part| match part.content.as_ref()? {
                        whalerein_proto::tool_result_part::Content::Text(text) => {
                            Some(text.text.clone())
                        }
                        _ => None,
                    })
                    .collect::<Vec<_>>()
                    .join("\n"),
            ),
            _ => None,
        })
        .collect()
}

const FIT_MARKER: &str = "Content truncated to the history page budget";

/// An ordinary page is `[prompt, 500 KiB command output, assistant answer]`
/// (plus newer follow-ups). The byte fallback belongs to the Hub for adapters
/// that hand back an over-budget page, and it must trim the heavy/old content
/// first: blanking the newest answer loses exactly the content the user opened
/// the conversation to read.
#[test]
fn fit_history_page_trims_old_heavy_tool_output_before_recent_answers() {
    const MAX_BYTES: usize = 384 * 1024;
    let heavy_output = format!("OLD-OUTPUT{}OLD-OUTPUT-TAIL", "x".repeat(500 * 1024));
    let mut page = fit_page(vec![
        fit_text_change("m-prompt", whalerein_proto::MessageRole::User, "the prompt"),
        fit_tool_change("m-tool", &heavy_output),
        fit_text_change(
            "m-finding",
            whalerein_proto::MessageRole::Assistant,
            "first finding",
        ),
        fit_text_change(
            "m-followup",
            whalerein_proto::MessageRole::User,
            "follow-up",
        ),
        fit_text_change(
            "m-answer",
            whalerein_proto::MessageRole::Assistant,
            "final answer",
        ),
    ]);
    let too_large = super::fit_history_page(&mut page, MAX_BYTES);
    let batch = page.batch.as_ref().unwrap();
    assert!(
        !too_large,
        "trimming the old heavy tool row must let the page fit the budget"
    );
    assert!(
        batch.encoded_len() <= MAX_BYTES,
        "the fitted page must respect max_bytes, got {} > {MAX_BYTES}",
        batch.encoded_len()
    );
    assert_eq!(
        batch.changes.len(),
        5,
        "rows stay in place as marked placeholders so cursors and continuation stay valid"
    );
    for (id, text) in [
        ("m-prompt", "the prompt"),
        ("m-finding", "first finding"),
        ("m-followup", "follow-up"),
        ("m-answer", "final answer"),
    ] {
        let message = fit_message(&page, id);
        assert_eq!(
            fit_texts(message),
            vec![text.to_string()],
            "{id} must be preserved verbatim; only older heavy content may be trimmed"
        );
        assert!(
            message
                .blocks
                .iter()
                .all(|block| block.block_id != "truncated"),
            "{id} must not be replaced by a truncation marker"
        );
    }
    let tool = fit_message(&page, "m-tool");
    assert_eq!(
        fit_texts(tool),
        vec![FIT_MARKER.to_string()],
        "the heavy tool row must be replaced by an explicit truncation marker"
    );
    assert!(
        tool.blocks
            .iter()
            .all(|block| block.block_id == "truncated"),
        "the trimmed row keeps only the truncation marker block"
    );
}

/// Trimming must be proportional: small normal histories stay untouched, a
/// page with two heavy rows trims only the older one needed to fit, and a
/// newest message that is itself over budget is marked rather than silently
/// left empty.
#[test]
fn fit_history_page_marks_trimmed_content_and_never_blanks_a_row() {
    const MAX_BYTES: usize = 384 * 1024;

    // A normal small history is returned unchanged without a false marker.
    let mut small = fit_page(vec![
        fit_text_change("m-1", whalerein_proto::MessageRole::User, "hi"),
        fit_text_change("m-2", whalerein_proto::MessageRole::Assistant, "hello"),
        fit_tool_change("m-3", "ok"),
        fit_text_change("m-4", whalerein_proto::MessageRole::Assistant, "done"),
    ]);
    let before = small.batch.as_ref().unwrap().encoded_len();
    assert!(!super::fit_history_page(&mut small, MAX_BYTES));
    assert_eq!(small.batch.as_ref().unwrap().encoded_len(), before);
    for id in ["m-1", "m-2", "m-3", "m-4"] {
        assert!(
            fit_message(&small, id)
                .blocks
                .iter()
                .all(|block| block.block_id != "truncated"),
            "small normal history row {id} must not be trimmed"
        );
    }

    // Only the oldest heavy row is trimmed when that is enough to fit.
    let older = format!("OLDER{}", "x".repeat(300 * 1024));
    let newer = format!("NEWER{}", "y".repeat(300 * 1024));
    let mut pair = fit_page(vec![
        fit_tool_change("m-older", &older),
        fit_tool_change("m-newer", &newer),
        fit_text_change(
            "m-answer",
            whalerein_proto::MessageRole::Assistant,
            "final answer",
        ),
    ]);
    assert!(!super::fit_history_page(&mut pair, MAX_BYTES));
    assert!(pair.batch.as_ref().unwrap().encoded_len() <= MAX_BYTES);
    assert_eq!(
        fit_texts(fit_message(&pair, "m-older")),
        vec![FIT_MARKER.to_string()],
        "the oldest heavy row is trimmed first"
    );
    let kept = fit_tool_outputs(fit_message(&pair, "m-newer"));
    assert_eq!(kept.len(), 1);
    assert!(
        kept[0].starts_with("NEWER"),
        "the newer heavy row stays intact when trimming the older one is enough"
    );
    assert_eq!(
        fit_texts(fit_message(&pair, "m-answer")),
        vec!["final answer".to_string()]
    );

    // A newest message that alone exceeds the budget can only be trimmed, but
    // it is replaced by an explicit marker and older small rows stay intact.
    let huge_answer = format!("ANSWER-HEAD{}ANSWER-TAIL", "a".repeat(500 * 1024));
    let mut newest_heavy = fit_page(vec![
        fit_text_change("m-prompt", whalerein_proto::MessageRole::User, "the prompt"),
        fit_text_change(
            "m-answer",
            whalerein_proto::MessageRole::Assistant,
            &huge_answer,
        ),
    ]);
    assert!(!super::fit_history_page(&mut newest_heavy, MAX_BYTES));
    assert!(newest_heavy.batch.as_ref().unwrap().encoded_len() <= MAX_BYTES);
    assert_eq!(
        fit_texts(fit_message(&newest_heavy, "m-prompt")),
        vec!["the prompt".to_string()],
        "trimming an oversized newest row must not also trim an older small row"
    );
    let answer = fit_message(&newest_heavy, "m-answer");
    assert_eq!(
        fit_texts(answer),
        vec![FIT_MARKER.to_string()],
        "an oversized newest row must be marked, never left silently blank"
    );
    assert!(answer
        .blocks
        .iter()
        .all(|block| block.block_id == "truncated"));
}

/// a small older prompt must stay intact when a newer heavy
/// row alone can absorb the overage. The floor applies to the chosen trim set,
/// not just to the "no single variant fits" branch.
#[test]
fn fit_history_page_spares_a_small_old_prompt_when_a_newer_heavy_row_absorbs_the_cut() {
    const MAX_BYTES: usize = 384 * 1024;
    let prompt = format!("PROMPT{}PROMPT-END", "p".repeat(2 * 1024));
    let heavy_output = format!("TOOL-OUTPUT{}TOOL-TAIL", "x".repeat(400 * 1024));
    let mut page = fit_page(vec![
        fit_text_change("m-prompt", whalerein_proto::MessageRole::User, &prompt),
        fit_tool_change("m-tool", &heavy_output),
        fit_text_change(
            "m-answer",
            whalerein_proto::MessageRole::Assistant,
            "final answer",
        ),
    ]);
    let too_large = super::fit_history_page(&mut page, MAX_BYTES);
    let batch = page.batch.as_ref().unwrap();
    assert!(
        !too_large,
        "trimming the 400 KiB tool row alone must fit the page"
    );
    assert!(
        batch.encoded_len() <= MAX_BYTES,
        "the fitted page must respect max_bytes, got {} > {MAX_BYTES}",
        batch.encoded_len()
    );
    assert_eq!(batch.changes.len(), 3, "rows are never dropped");
    let prompt_row = fit_message(&page, "m-prompt");
    assert_eq!(
        fit_texts(prompt_row),
        vec![prompt],
        "the small older prompt must stay verbatim when the newer heavy row can absorb the cut"
    );
    assert!(
        prompt_row
            .blocks
            .iter()
            .all(|block| block.block_id != "truncated"),
        "the small older prompt must not be turned into a truncation marker"
    );
    let tool_row = fit_message(&page, "m-tool");
    assert_eq!(
        fit_texts(tool_row),
        vec![FIT_MARKER.to_string()],
        "the heavy tool row absorbs the cut as an explicit marker"
    );
    assert_eq!(
        fit_texts(fit_message(&page, "m-answer")),
        vec!["final answer".to_string()],
        "the newest answer stays intact"
    );
}

/// rows that each save less than the floor can still fit a
/// page collectively. The fallback must trim the oldest rows as a group before
/// reporting PayloadTooLarge, never dropping rows or blanking the newest answer.
#[test]
fn fit_history_page_trims_multiple_sub_floor_rows_collectively_before_failing() {
    const MAX_BYTES: usize = 32 * 1024;
    const ROWS: usize = 36;
    let minimum_saving = (MAX_BYTES / 32).clamp(2, 1024);
    let text_for = |index: usize| {
        let tag = format!("ROW-{index:02}-");
        format!("{tag}{}", "z".repeat(1000 - tag.len()))
    };
    let mut changes: Vec<_> = (0..ROWS)
        .map(|index| {
            fit_text_change(
                &format!("m-{index:02}"),
                whalerein_proto::MessageRole::User,
                &text_for(index),
            )
        })
        .collect();
    changes.push(fit_text_change(
        "m-answer",
        whalerein_proto::MessageRole::Assistant,
        "final answer after thirty-six small rows",
    ));
    let mut page = fit_page(changes);
    let original_len = page.batch.as_ref().unwrap().encoded_len();
    assert!(original_len > MAX_BYTES);
    // Each individual row's marker-only saving is below the floor: the old
    // algorithm refused every one and failed the page.
    let mut probe = page.clone();
    let first = &mut probe.batch.as_mut().unwrap().changes[0]
        .message
        .as_mut()
        .unwrap()
        .blocks;
    first.clear();
    first.push(whalerein_proto::ContentBlock {
        block_id: "truncated".into(),
        content: Some(whalerein_proto::content_block::Content::Text(
            whalerein_proto::TextContent {
                text: FIT_MARKER.into(),
            },
        )),
    });
    let saving = original_len - probe.batch.as_ref().unwrap().encoded_len();
    assert!(
        saving < minimum_saving,
        "test setup: one row must save {saving} < floor {minimum_saving} for the collective-fallback case"
    );
    assert!(
        saving.saturating_mul(ROWS) >= original_len - MAX_BYTES,
        "test setup: the rows collectively have enough reduction to fit"
    );

    let too_large = super::fit_history_page(&mut page, MAX_BYTES);
    let batch = page.batch.as_ref().unwrap();
    assert!(
        !too_large,
        "several sub-floor trims together must fit the page instead of returning PayloadTooLarge"
    );
    assert!(
        batch.encoded_len() <= MAX_BYTES,
        "the fitted page must respect max_bytes, got {} > {MAX_BYTES}",
        batch.encoded_len()
    );
    assert_eq!(batch.changes.len(), ROWS + 1, "rows are never dropped");
    let trimmed: Vec<usize> = (0..ROWS)
        .filter(|&index| {
            let row = fit_message(&page, &format!("m-{index:02}"));
            row.blocks.iter().any(|block| block.block_id == "truncated")
        })
        .collect();
    assert!(
        trimmed.len() >= 2,
        "the collective fallback must trim multiple sub-floor rows, got {trimmed:?}"
    );
    let prefix: Vec<usize> = (0..trimmed.len()).collect();
    assert_eq!(
        trimmed, prefix,
        "only the oldest rows are trimmed; newer small rows stay intact"
    );
    for index in 0..ROWS {
        let row = fit_message(&page, &format!("m-{index:02}"));
        if index < trimmed.len() {
            assert_eq!(
                fit_texts(row),
                vec![FIT_MARKER.to_string()],
                "trimmed row {index} carries only the explicit truncation marker"
            );
            assert!(
                row.blocks.iter().all(|block| block.block_id == "truncated"),
                "trimmed row {index} must not keep partial blocks"
            );
        } else {
            assert_eq!(
                fit_texts(row),
                vec![text_for(index)],
                "row {index} is newer than the trimmed prefix and must stay intact"
            );
        }
    }
    assert_eq!(
        fit_texts(fit_message(&page, "m-answer")),
        vec!["final answer after thirty-six small rows".to_string()],
        "the newest answer must never be blanked or trimmed when older rows suffice"
    );
}

/// when even the most aggressive marker-only trims cannot
/// fit, the function reports true (PayloadTooLarge) but still keeps every row
/// and never leaves a message with zero blocks.
#[test]
fn fit_history_page_reports_an_impossible_budget_without_dropping_or_blanking_rows() {
    let mut page = fit_page(vec![
        fit_text_change("m-prompt", whalerein_proto::MessageRole::User, "the prompt"),
        fit_tool_change("m-tool", &"x".repeat(8 * 1024)),
        fit_text_change(
            "m-answer",
            whalerein_proto::MessageRole::Assistant,
            "final answer",
        ),
    ]);
    let too_large = super::fit_history_page(&mut page, 64);
    assert!(
        too_large,
        "a budget below the marker-only page size must report PayloadTooLarge"
    );
    let batch = page.batch.as_ref().unwrap();
    assert_eq!(
        batch.changes.len(),
        3,
        "an impossible budget still never drops rows"
    );
    for change in &batch.changes {
        let message = change.message.as_ref().expect("rows keep their messages");
        assert!(
            !message.blocks.is_empty(),
            "no row may be silently blanked, including the newest answer"
        );
    }
    let answer = fit_message(&page, "m-answer");
    assert!(
        fit_texts(answer) == vec![FIT_MARKER.to_string()]
            || fit_texts(answer) == vec!["final answer".to_string()],
        "the newest answer is either kept or explicitly marked, never blank: {:?}",
        fit_texts(answer)
    );
}

#[tokio::test]
async fn runtime_snapshot_reads_installed_diagnostics_metrics_and_channels() {
    use crate::observe::metrics::HubMetrics;
    use crate::observe::Diagnostics;
    use crate::runtime::{CloudState, ErrorLayer};

    let (hub, router, mut device) = fixture().await;
    let diagnostics = Arc::new(Diagnostics::new());
    let metrics = Arc::new(HubMetrics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));
    router.set_hub_metrics(Arc::clone(&metrics));

    // Installing the route records the ready timestamp through the metrics
    // handle; a reconnect is counted once per connection reset.
    router.set_cloud_route(super::CloudRoute {
        service: "service".into(),
        environment: "local".into(),
        node_id: "node-1".into(),
        incarnation: "inc-1".into(),
        generation: 3,
        workspace_id: "ws-1".into(),
        issuer: "https://cloud.example".into(),
        audience: "https://access.example".into(),
    });
    assert_eq!(
        metrics.cloud_last_ready_unix_ms(),
        None,
        "installing a route is not a WebSocket connection"
    );
    assert_eq!(metrics.cloud_state(), CloudState::Connecting);
    // The WebSocket transport calls this only after the handshake completes.
    router.note_cloud_ready();
    assert!(metrics.cloud_last_ready_unix_ms().is_some());
    assert_eq!(metrics.cloud_state(), CloudState::Ready);
    metrics.mark_cloud_ready(1_700_000_000_000);
    router.reset_connection();
    router.reset_connection();
    assert_eq!(metrics.cloud_reconnects(), 2);
    // The real WebSocket connection is followed by Access's authoritative final
    // replay; settle it before the test opens a new channel.
    replay_final_revocation(&router, &device).await;

    // One recorded diagnostic must count once, not once per observability
    // surface.
    router.record_transport_error(
        "transport_connection_failed",
        "the relay connection failed; retrying",
    );
    assert_eq!(diagnostics.len(), 1);
    assert_eq!(metrics.errors_total(), 1);

    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let _watch = open_watch(&router, &mut device, "q-watch", &session).await;

    let snapshot = router
        .runtime_snapshot(&DeviceId::parse(PHONE).unwrap())
        .expect("the granted device reads its snapshot");
    assert_eq!(snapshot.cloud.state, CloudState::Ready);
    assert_eq!(snapshot.cloud.reconnects, 2);
    assert_eq!(snapshot.cloud.last_ready_unix_ms, Some(1_700_000_000_000));
    assert!(snapshot
        .recent_errors
        .iter()
        .any(|error| error.code == "transport_connection_failed"
            && error.layer == ErrorLayer::Transport));
    assert_eq!(snapshot.channels.len(), 1);
    assert_eq!(snapshot.open_channels(), 1);
    assert_eq!(snapshot.watches.len(), 1);
    assert_eq!(snapshot.active_watches(), 1);
    assert_eq!(snapshot.sources.len(), 2);
    let product = snapshot
        .sources
        .iter()
        .find(|source| source.product == "synthetic")
        .expect("the product source is projected");
    assert_eq!(product.state, crate::runtime::SourceState::Attached);
    let host = snapshot
        .sources
        .iter()
        .find(|source| source.product == crate::runtime::HOST_SOURCE)
        .expect("Host-owned channels are projected as the Host pseudo-source");
    assert_eq!(host.channels, snapshot.channels.len());
    assert_eq!(host.watches, snapshot.watches.len());
    assert_eq!(
        snapshot.started_at_unix_ms,
        crate::runtime::process_started_at_unix_ms()
    );
}

#[tokio::test]
async fn owner_presence_groups_devices_and_disconnect_is_local_and_scoped() {
    let (hub, router, mut phone) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut phone).await;
    let session = only_session(&router, &mut phone).await;
    let watch = open_watch(&router, &mut phone, "presence-watch", &session).await;
    let original = router.owner_snapshot(Default::default());
    let activity = original.clients[0].last_activity + 5;
    router
        .channel_registry
        .note_watch_delivery(&watch, activity);
    reconnect(&router, &mut phone, "phone-send-channel").await;

    let mut laptop = Device::new();
    laptop.id = "fixture-laptop".into();
    laptop.channel_id = "fixture-laptop-channel".into();
    laptop.grant_id = hub
        .admit_cloud_paired(&DeviceId::parse(laptop.id.clone()).unwrap(), &laptop.public)
        .unwrap()
        .grant_id;
    establish(&router, &mut laptop).await;
    let owner = router.owner_snapshot(Default::default());
    assert_eq!(owner.runtime.connected_clients, 2);
    assert_eq!(owner.clients.len(), 2);
    assert_eq!(owner.paired_devices.len(), 2);
    let current = owner
        .clients
        .iter()
        .find(|client| client.device_id == PHONE)
        .unwrap();
    assert_eq!(current.connected_at, original.clients[0].connected_at);
    assert!(current.last_activity >= activity);
    assert_eq!(current.watches, 1);
    assert_eq!(current.sessions, 1);
    assert_eq!(current.agents.len(), 1);

    let remote = router
        .runtime_snapshot(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .to_json()
        .unwrap();
    assert!(!remote.contains(PHONE));
    assert!(!remote.contains(&laptop.id));
    assert!(!remote.contains(&session));
    assert!(matches!(
        router.revoke_device(PHONE),
        Err(crate::HubError::RightDenied)
    ));
    assert!(matches!(
        router.decide_pairing("unknown", true),
        Err(crate::HubError::RightDenied)
    ));
    router.disconnect_device(PHONE);
    let owner = router.owner_snapshot(Default::default());
    assert_eq!(owner.clients.len(), 1);
    assert_eq!(owner.clients[0].device_id, laptop.id);
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_some());
    hub.set_authority(
        AuthorityId::cloud("acct", "other-ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let owner = router.owner_snapshot(Default::default());
    assert!(owner.clients.is_empty());
    assert!(owner.paired_devices.is_empty());
}

#[tokio::test]
async fn runtime_snapshot_without_observability_does_not_invent_readiness() {
    use crate::runtime::CloudState;

    let (_hub, router, _device) = fixture().await;
    router.set_cloud_route(super::CloudRoute {
        service: "service".into(),
        environment: "local".into(),
        node_id: "node-1".into(),
        incarnation: "inc-1".into(),
        generation: 3,
        workspace_id: "ws-1".into(),
        issuer: "https://cloud.example".into(),
        audience: "https://access.example".into(),
    });

    let snapshot = router
        .runtime_snapshot(&DeviceId::parse(PHONE).unwrap())
        .expect("the granted device reads its snapshot");
    assert_eq!(
        snapshot.cloud.state,
        CloudState::Connecting,
        "a route without a live WebSocket handshake is not ready"
    );
    assert_eq!(snapshot.cloud.reconnects, 0);
    assert_eq!(
        snapshot.cloud.last_ready_unix_ms, None,
        "no live handshake must not fabricate a ready timestamp"
    );
    assert!(snapshot.recent_errors.is_empty());
    assert!(snapshot.channels.is_empty());
    assert!(snapshot.watches.is_empty());
}

#[tokio::test]
async fn operations_metric_counts_confirmed_and_denied_once() {
    use crate::observe::metrics::HubMetrics;

    let (hub, router, mut device) = fixture().await;
    let metrics = Arc::new(HubMetrics::new());
    router.set_hub_metrics(Arc::clone(&metrics));
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let send = || RequestPayload {
        payload: Some(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: session.clone(),
                text: "hello".into(),
                delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                images: Vec::new(),
                ..Default::default()
            },
        )),
    };
    let confirmed = query_host(&router, &mut device, "q-metric-confirmed", send()).await;
    assert_eq!(confirmed.error_code, 0, "{confirmed:?}");
    assert!(
        metrics
            .render_prometheus()
            .contains("whalerein_hub_operations_total{kind=\"send\",outcome=\"confirmed\"} 1"),
        "{}",
        metrics.render_prometheus()
    );

    // Remove the command right after the channel was established. The next
    // admission is denied before dispatch but must still be counted.
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let grant = hub
        .store()
        .active_grant_for_device(&authority, PHONE)
        .expect("grant lookup")
        .expect("active grant");
    hub.store()
        .update_grant_rights(
            &authority,
            &grant.grant_id,
            Rights {
                read: true,
                watch: true,
                command: false,
                approve: true,
                attach: true,
            },
        )
        .expect("rights update");

    let denied = query_host(&router, &mut device, "q-metric-denied", send()).await;
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32,
        "{denied:?}"
    );

    let text = metrics.render_prometheus();
    assert!(
        text.contains("whalerein_hub_operations_total{kind=\"send\",outcome=\"confirmed\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_operations_total{kind=\"send\",outcome=\"denied\"} 1"),
        "{text}"
    );
}

#[tokio::test]
async fn host_pseudo_source_counts_live_channels_and_watches_once() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let _watch = open_watch(&router, &mut device, "q-host-source-watch", &session).await;

    let snapshot = router
        .runtime_snapshot(&DeviceId::parse(PHONE).unwrap())
        .expect("the granted device reads its snapshot");

    let host = snapshot
        .sources
        .iter()
        .find(|source| source.product == crate::runtime::HOST_SOURCE)
        .expect("the Host pseudo-source is present while it owns live channels");
    assert_eq!(host.channels, 1);
    assert_eq!(host.watches, 1);

    // Product rows must not re-count Host-owned summaries.
    let product_channels: usize = snapshot
        .sources
        .iter()
        .filter(|source| source.product != crate::runtime::HOST_SOURCE)
        .map(|source| source.channels)
        .sum();
    let product_watches: usize = snapshot
        .sources
        .iter()
        .filter(|source| source.product != crate::runtime::HOST_SOURCE)
        .map(|source| source.watches)
        .sum();
    assert_eq!(product_channels, 0);
    assert_eq!(product_watches, 0);
    assert_eq!(host.channels + product_channels, snapshot.channels.len());
    assert_eq!(host.watches + product_watches, snapshot.watches.len());
}

#[tokio::test]
async fn cloud_status_reports_the_latest_transport_failure() {
    use crate::observe::Diagnostics;
    use crate::runtime::ErrorLayer;

    let (_hub, router, _device) = fixture().await;
    router.set_diagnostics(Arc::new(Diagnostics::new()));

    router.record_transport_error(
        "transport_connection_failed",
        "the relay connection failed password=hunter2",
    );
    router.record_transport_error(
        "transport_connection_failed",
        "the relay connection failed Authorization: Bearer top-secret",
    );
    // An unrelated later diagnostic must not replace the latest relay failure.
    router.record_diagnostic(
        "store_write_failed",
        ErrorLayer::Store,
        "a local history write failed",
    );

    let error = router
        .cloud_status()
        .last_error
        .expect("a Transport diagnostic feeds cloud.last_error");
    assert_eq!(error.code, "transport_connection_failed");
    assert_eq!(error.layer, ErrorLayer::Transport);
    assert!(
        error.message.contains("the relay connection failed"),
        "{}",
        error.message
    );
    assert!(!error.message.contains("hunter2"));
    assert!(!error.message.contains("top-secret"));

    // A newer Cloud diagnostic outranks the older Transport one.
    router.record_diagnostic(
        "cloud_route_rejected",
        ErrorLayer::Cloud,
        "the relay rejected the route",
    );
    let latest = router
        .cloud_status()
        .last_error
        .expect("the newest relevant diagnostic wins");
    assert_eq!(latest.code, "cloud_route_rejected");
    assert_eq!(latest.layer, ErrorLayer::Cloud);
}

#[tokio::test]
async fn attachment_open_requires_the_attach_right_not_just_read() {
    use crate::synthetic::{session, SyntheticInstanceSpec};
    use crate::NativeAttachmentRef;

    let (hub, _router, _device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-attach-right",
        "reg-attach-right",
        "reg-attach-right",
        crate::StoreKind::Isolated,
    )
    .with_session(session("native-1", "One", true, true, None))
    .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-attach-right").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();

    // A grant that can read the session list and history cannot open native
    // attachment bytes.
    let reader = DeviceId::parse("reader").unwrap();
    hub.admit_cloud_device(
        &reader,
        crate::PublicKeyRef::from_public_key(b"reader"),
        Rights {
            read: true,
            ..Rights::NONE
        },
    )
    .unwrap();
    let list = hub.sessions(&reader, &instance.public_id).unwrap();
    let session = list.sessions.first().unwrap().session_id.clone();
    let native = NativeAttachmentRef {
        attachment_id: "att-1".into(),
        media_type: "text/plain".into(),
        width: None,
        height: None,
        bytes: Some(5),
        name: Some("note.txt".into()),
    };
    let error = hub
        .attachment_open(&reader, session.as_str(), &native)
        .await
        .unwrap_err();
    assert!(
        matches!(error, crate::HubError::RightDenied),
        "a read-only grant is denied attachment open: {error:?}"
    );
}

#[tokio::test]
async fn retired_approval_and_question_aliases_are_not_readable_by_public_id() {
    use crate::synthetic::{session, SyntheticInstanceSpec};
    use crate::{ApprovalRequest, NativeSessionId, QuestionOption, QuestionRequest};

    let (hub, _router, _device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-retired",
        "reg-retired",
        "reg-retired",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(session("native-1", "One", true, true, None))]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-retired").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();

    let device = DeviceId::parse(PHONE).unwrap();
    let list = hub.sessions(&device, &instance.public_id).unwrap();
    let public_session = list.sessions[0].session_id.clone();
    let authority = hub.authority().unwrap().authority.as_str().to_string();
    let approval = hub
        .store()
        .alias_approval(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &ApprovalRequest {
                native_id: "approval-1".into(),
                session: NativeSessionId("native-1".into()),
                turn: None,
                tool_name: "shell".into(),
                call_id: "call-1".into(),
                reason: "run".into(),
                version: 1,
                expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
                native_guard: "guard".into(),
            },
        )
        .unwrap();
    let question = hub
        .store()
        .alias_question(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &QuestionRequest {
                native_id: "question-1".into(),
                session: NativeSessionId("native-1".into()),
                turn: None,
                prompt: "Pick one".into(),
                options: vec![QuestionOption {
                    id: "a".into(),
                    label: "Alpha".into(),
                }],
                allows_free_text: false,
                answers: Some(1),
                version: 1,
                expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
                native_guard: "guard".into(),
            },
        )
        .unwrap();
    let approval_id = crate::PublicApprovalId::from_hex(&approval.public_id).unwrap();
    let question_id = crate::PublicQuestionId::from_hex(&question.public_id).unwrap();
    assert!(hub.approval(&device, &approval_id).is_ok());
    assert!(hub.question(&device, &question_id).is_ok());

    hub.set_checked(&instance.public_id, false).unwrap();
    assert!(
        matches!(
            hub.approval(&device, &approval_id),
            Err(crate::HubError::ApprovalNotFound)
        ),
        "an unchecked instance retires its approval alias"
    );
    assert!(
        matches!(
            hub.question(&device, &question_id),
            Err(crate::HubError::QuestionNotFound)
        ),
        "an unchecked instance retires its question alias"
    );
}

#[tokio::test]
async fn recycled_native_id_with_a_new_turn_retires_the_old_public_alias() {
    use crate::synthetic::{session, SyntheticInstanceSpec};
    use crate::{ApprovalRequest, NativeSessionId, NativeTurnId, QuestionOption, QuestionRequest};

    let (hub, _router, _device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-turn",
        "reg-turn",
        "reg-turn",
        crate::StoreKind::Isolated,
    )
    .with_session(session("native-1", "One", true, true, None))]));
    hub.register_adapter(adapter.clone()).unwrap();
    let candidate = adapter.candidate("reg-turn").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();

    let device = DeviceId::parse(PHONE).unwrap();
    let public_session = hub.sessions(&device, &instance.public_id).unwrap().sessions[0]
        .session_id
        .clone();
    let authority = hub.authority().unwrap().authority.as_str().to_string();
    let expires_at_unix_ms = crate::util::now_unix_ms() + 60_000;
    let approval = |turn: &str| ApprovalRequest {
        native_id: "approval-1".into(),
        session: NativeSessionId("native-1".into()),
        turn: Some(NativeTurnId(turn.into())),
        tool_name: "shell".into(),
        call_id: "call-1".into(),
        reason: "run".into(),
        version: 1,
        expires_at_unix_ms,
        native_guard: "guard".into(),
    };
    let old_approval = hub
        .store()
        .alias_approval(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &approval("turn-1"),
        )
        .unwrap();
    let old_approval_id = crate::PublicApprovalId::from_hex(&old_approval.public_id).unwrap();
    assert!(hub.approval(&device, &old_approval_id).is_ok());
    let same_approval = hub
        .store()
        .alias_approval(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &approval("turn-1"),
        )
        .unwrap();
    assert_eq!(old_approval.public_id, same_approval.public_id);
    let new_approval = hub
        .store()
        .alias_approval(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &approval("turn-2"),
        )
        .unwrap();
    assert_ne!(old_approval.public_id, new_approval.public_id);
    let new_approval_id = crate::PublicApprovalId::from_hex(&new_approval.public_id).unwrap();
    assert!(matches!(
        hub.approval(&device, &old_approval_id),
        Err(crate::HubError::ApprovalNotFound)
    ));
    assert!(hub.approval(&device, &new_approval_id).is_ok());

    let question = |turn: &str| QuestionRequest {
        native_id: "question-1".into(),
        session: NativeSessionId("native-1".into()),
        turn: Some(NativeTurnId(turn.into())),
        prompt: "Pick one".into(),
        options: vec![QuestionOption {
            id: "a".into(),
            label: "Alpha".into(),
        }],
        allows_free_text: false,
        answers: Some(1),
        version: 1,
        expires_at_unix_ms,
        native_guard: "guard".into(),
    };
    let old_question = hub
        .store()
        .alias_question(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &question("turn-1"),
        )
        .unwrap();
    let old_question_id = crate::PublicQuestionId::from_hex(&old_question.public_id).unwrap();
    assert!(hub.question(&device, &old_question_id).is_ok());
    let same_question = hub
        .store()
        .alias_question(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &question("turn-1"),
        )
        .unwrap();
    assert_eq!(old_question.public_id, same_question.public_id);
    let new_question = hub
        .store()
        .alias_question(
            &authority,
            &instance.public_id,
            &instance.incarnation,
            public_session.as_str(),
            &question("turn-2"),
        )
        .unwrap();
    assert_ne!(old_question.public_id, new_question.public_id);
    let new_question_id = crate::PublicQuestionId::from_hex(&new_question.public_id).unwrap();
    assert!(matches!(
        hub.question(&device, &old_question_id),
        Err(crate::HubError::QuestionNotFound)
    ));
    assert!(hub.question(&device, &new_question_id).is_ok());
}

#[tokio::test]
async fn host_rejects_unknown_request_kinds_instead_of_dropping_them() {
    use whalerein_proto::{ErrorCode, OnlineStatus};

    // `UNSPECIFIED` is rejected with `invalid_argument` (see the control-request
    // test below). A value this build does not know, for example a request kind
    // added by a newer Access/Core, is the same deterministic protocol error:
    // dropping the frame silently would leave Access retrying it to the deadline
    // and present a timeout to the user instead of a definite rejection.
    let (_hub, router, device) = fixture().await;
    let mut unknown = request(
        "unknown-kind",
        RequestKind::HostClients,
        &device,
        Vec::new(),
    );
    unknown.kind = 99;
    let result = router
        .handle(unknown)
        .await
        .expect("an unknown request kind must get a definite rejection");
    assert_eq!(result.status, OnlineStatus::Rejected as i32);
    assert_eq!(result.error_code, ErrorCode::InvalidArgument as i32);
}

#[tokio::test]
async fn host_rejects_out_of_scope_and_unavailable_control_requests() {
    use whalerein_proto::{ErrorCode, OnlineStatus, ScopedAuthority};

    let (_hub, router, device) = fixture().await;
    let valid = request("scope-check", RequestKind::HostClients, &device, Vec::new());
    let mut wrong_host = valid.clone();
    wrong_host.host_id = "other-host".into();
    let mut invalid_device = valid.clone();
    invalid_device.device_id = "invalid device".into();
    let mut unspecified = valid;
    unspecified.kind = RequestKind::Unspecified as i32;
    let authority_without_cloud = request(
        "scope-authority",
        RequestKind::Authority,
        &device,
        ScopedAuthority::default().encode_to_vec(),
    );
    let malformed_proof = request(
        "scope-proof",
        RequestKind::SessionProof,
        &device,
        vec![0xff],
    );

    for (request, code) in [
        (wrong_host, ErrorCode::Forbidden),
        (invalid_device, ErrorCode::InvalidArgument),
        (unspecified, ErrorCode::InvalidArgument),
        (authority_without_cloud, ErrorCode::Unavailable),
        (malformed_proof, ErrorCode::InvalidArgument),
    ] {
        let request_id = request.request_id.clone();
        let result = router.handle(request).await.expect("typed rejection");
        assert_eq!(result.request_id, request_id);
        assert_eq!(result.status, OnlineStatus::Rejected as i32);
        assert_eq!(result.error_code, code as i32);
    }
}

#[tokio::test]
async fn expired_queries_and_commands_are_rejected_before_dispatch() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let expired = crate::util::now_unix_ms().saturating_sub(1);

    let list = RequestPayload {
        payload: Some(request_payload::Payload::ListSessions(ListSessions {
            instance_id: None,
            ..Default::default()
        })),
    };
    let aad_bytes = aad(&device, "q-expired", expired);
    let frame = device.seal(&aad_bytes, &list);
    let mut query = request(
        "q-expired",
        RequestKind::Query,
        &device,
        frame.encode_to_vec(),
    );
    query.expires_at_unix_ms = expired;
    let result = router.handle(query).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );

    let command = RequestPayload {
        payload: Some(request_payload::Payload::SendMessage(
            whalerein_proto::SendMessage {
                session_id: "0123456789abcdef0123456789abcdef".into(),
                text: "hello".into(),
                delivery_mode: 0,
                images: Vec::new(),
                ..Default::default()
            },
        )),
    };
    let aad_bytes = aad(&device, "c-expired", expired);
    let frame = device.seal(&aad_bytes, &command);
    let mut command = request(
        "c-expired",
        RequestKind::Command,
        &device,
        frame.encode_to_vec(),
    );
    command.expires_at_unix_ms = expired;
    let result = router.handle(command).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );
}

fn authority_fixture_route() -> super::CloudRoute {
    super::CloudRoute {
        service: "service".into(),
        environment: "local".into(),
        node_id: "node-1".into(),
        incarnation: "inc-1".into(),
        generation: 7,
        workspace_id: "ws-1".into(),
        issuer: "https://cloud.example".into(),
        audience: "https://access.example".into(),
    }
}

fn signed_authority(
    route: &super::CloudRoute,
    signing: &ed25519_dalek::SigningKey,
    workspace: &str,
    session: &str,
) -> whalerein_proto::ScopedAuthority {
    let now = crate::util::now_unix_ms();
    signed_authority_with_proof_key(route, signing, workspace, session, [3u8; 32], now)
}

/// A Cloud-signed permit with a caller-chosen immutable App-session proof key
/// and `issued_at`.
fn signed_authority_with_proof_key(
    route: &super::CloudRoute,
    signing: &ed25519_dalek::SigningKey,
    workspace: &str,
    session: &str,
    proof_public_key: [u8; 32],
    issued_at_unix_ms: i64,
) -> whalerein_proto::ScopedAuthority {
    signed_authority_parts(
        route,
        signing,
        workspace,
        session,
        "authority-1",
        PHONE,
        proof_public_key,
        issued_at_unix_ms,
        issued_at_unix_ms + 30_000,
    )
}

/// Fully parameterized permit for idempotency/supersede tests.
#[allow(clippy::too_many_arguments)]
fn signed_authority_parts(
    route: &super::CloudRoute,
    signing: &ed25519_dalek::SigningKey,
    workspace: &str,
    session: &str,
    authority_id: &str,
    device: &str,
    proof_public_key: [u8; 32],
    issued_at_unix_ms: i64,
    expires_at_unix_ms: i64,
) -> whalerein_proto::ScopedAuthority {
    use ed25519_dalek::Signer as _;
    let mut authority = whalerein_proto::ScopedAuthority {
        auth_version: "whalerein/v1/scoped-authority-v2".into(),
        authority_id: authority_id.into(),
        issuer: route.issuer.clone(),
        audience: route.audience.clone(),
        environment: route.environment.clone(),
        workspace_id: workspace.into(),
        host_id: "host-1".into(),
        device_id: device.into(),
        session_id: session.into(),
        session_proof_public_key: proof_public_key.to_vec(),
        policy_revision: "r1".into(),
        issued_at_unix_ms,
        expires_at_unix_ms,
        key_id: "key-1".into(),
        signature: Vec::new(),
    };
    authority.signature = signing
        .sign(super::authority_canonical(&authority).as_bytes())
        .to_bytes()
        .to_vec();
    authority
}

async fn proof_query(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    device_session_id: &str,
) -> HostResult {
    let payload = RequestPayload {
        payload: Some(request_payload::Payload::ListSessions(ListSessions {
            instance_id: None,
            ..Default::default()
        })),
    };
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad(device, id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(id, RequestKind::Query, device, frame.encode_to_vec());
    request.expires_at_unix_ms = expires;
    request.device_session_id = device_session_id.into();
    request.proof_expected = true;
    router.handle(request).await.unwrap()
}

#[tokio::test]
async fn proof_expected_requires_an_installed_authority_for_the_exact_scope() {
    use ed25519_dalek::SigningKey;

    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-proof").await;
    establish(&router, &mut device).await;
    let route = authority_fixture_route();
    let signing = SigningKey::from_bytes(&[7u8; 32]);
    router.set_authority_public_key(signing.verifying_key().to_bytes());
    router.set_cloud_route(route.clone());

    // No installed authority: the request is rejected before decryption and
    // before any Hub dispatch.
    let missing = proof_query(&router, &mut device, "proof-missing", "session-1").await;
    assert_eq!(
        missing.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        missing.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    // A correctly signed permit for another workspace is never installed.
    let foreign = signed_authority(&route, &signing, "other-workspace", "session-1");
    let staged = router
        .handle(request(
            "authority-foreign",
            RequestKind::Authority,
            &device,
            foreign.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        staged.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        staged.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    assert_eq!(
        router.session_authority_count(),
        0,
        "a foreign-workspace permit is never staged"
    );

    // The exact-scope permit is staged and then authorizes the proof-bound
    // request.
    let permit = signed_authority(&route, &signing, "ws-1", "session-1");
    let staged = router
        .handle(request(
            "authority-local",
            RequestKind::Authority,
            &device,
            permit.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        staged.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    assert_eq!(router.session_authority_count(), 1);
    let allowed = proof_query(&router, &mut device, "proof-allowed", "session-1").await;
    assert_eq!(
        allowed.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{allowed:?}"
    );
    let wrong_session = proof_query(&router, &mut device, "proof-other", "session-2").await;
    assert_eq!(
        wrong_session.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        wrong_session.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn an_authority_switch_closes_watches_forwarded_for_the_old_authority() {
    use crate::synthetic::{session, SyntheticInstanceSpec};

    let (hub, _router, _device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-switch",
        "reg-switch",
        "reg-switch",
        crate::StoreKind::Isolated,
    )
    .with_session(session("native-1", "One", true, true, None))]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-switch").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();

    let device = DeviceId::parse(PHONE).unwrap();
    let session_id = hub.sessions(&device, &instance.public_id).unwrap().sessions[0]
        .session_id
        .clone();
    let mut events = hub.watch(&device, &session_id).await.unwrap().events;
    let mut first = session("native-1", "Two", true, true, None);
    first.title = "Two".into();
    adapter.emit("reg-switch", crate::SourceEvent::SessionUpserted(first));
    let delivered = tokio::time::timeout(Duration::from_secs(2), events.recv())
        .await
        .expect("the watch was live before the switch");
    assert!(matches!(
        delivered,
        Some(crate::RoutedEvent::SessionUpserted { .. })
    ));

    hub.set_authority(
        AuthorityId::cloud("acct", "replacement").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let mut later = session("native-1", "Three", true, true, None);
    later.title = "Three".into();
    adapter.emit("reg-switch", crate::SourceEvent::SessionUpserted(later));
    let drained = tokio::time::timeout(Duration::from_secs(2), async {
        while let Some(event) = events.recv().await {
            assert!(
                !matches!(event, crate::RoutedEvent::SessionUpserted { .. }),
                "an old-authority watch must not deliver another session event"
            );
        }
    })
    .await;
    assert!(
        drained.is_ok(),
        "the old-authority watch is closed after the switch"
    );
}

#[tokio::test]
async fn reordered_inventory_returns_snapshot_required_instead_of_skipping_a_session() {
    use crate::synthetic::{session, SyntheticInstanceSpec};

    let (hub, router, mut device) = fixture().await;
    let oldest = {
        let mut value = session("native-1", "One", true, true, None);
        value.updated_at_unix_ms = 1_700_000_000_000;
        value
    };
    let middle = {
        let mut value = session("native-2", "Two", true, true, None);
        value.updated_at_unix_ms = 1_700_000_001_000;
        value
    };
    let newest = {
        let mut value = session("native-3", "Three", true, true, None);
        value.updated_at_unix_ms = 1_700_000_002_000;
        value
    };
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-pages-reorder",
        "reg-pages-reorder",
        "reg-pages-reorder",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(oldest.clone())
    .with_session(middle.clone())
    .with_session(newest.clone())]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-pages-reorder").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;

    let first = query(
        &router,
        &mut device,
        "q-reorder-1",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                limit: 2,
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(first) = first.payload.unwrap() else {
        panic!("expected a session list");
    };
    assert_eq!(first.sessions.len(), 2);
    let cursor = first.next_cursor.expect("first page has a cursor");

    // Reorder the source inventory so the old cursor position would move. The
    // Host must refuse the stale page rather than silently omit a session.
    let mut reordered_middle = middle.clone();
    reordered_middle.updated_at_unix_ms = 1_700_000_003_000;
    adapter.set_inventory("reg-pages-reorder", vec![newest, oldest, reordered_middle]);
    hub.refresh_inventory(&instance.public_id).await.unwrap();

    let second = query_host(
        &router,
        &mut device,
        "q-reorder-2",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                cursor: Some(cursor),
                limit: 2,
                ..Default::default()
            })),
        },
    )
    .await;
    assert_eq!(second.status, whalerein_proto::OnlineStatus::Failed as i32);
    assert_eq!(
        second.error_code,
        whalerein_proto::ErrorCode::SnapshotRequired as i32
    );
}

#[tokio::test]
async fn source_catalog_generation_advances_when_a_later_instance_changes() {
    use crate::synthetic::{session, SyntheticInstanceSpec};

    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new(
            "reg-gen-a",
            "reg-gen-a",
            "reg-gen-a",
            crate::StoreKind::Isolated,
        )
        .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new(
            "reg-gen-b",
            "reg-gen-b",
            "reg-gen-b",
            crate::StoreKind::Isolated,
        )
        .with_session(session("native-b", "B", true, true, None)),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let mut instance_b = None;
    for registration in ["reg-gen-a", "reg-gen-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
        if registration == "reg-gen-b" {
            instance_b = Some(instance.public_id);
        }
    }
    establish(&router, &mut device).await;

    let catalog = query(
        &router,
        &mut device,
        "q-gen-1",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("expected a source catalog");
    };
    let first_generation = catalog.visibility_generation;
    let later = instance_b.expect("second instance attached");

    // Toggle the second instance only. The first instance stays at its initial
    // generation, so a first-row projection cannot observe this change.
    hub.set_checked(&later, false).unwrap();
    hub.set_checked(&later, true).unwrap();
    hub.refresh_inventory(&later).await.unwrap();

    let catalog = query(
        &router,
        &mut device,
        "q-gen-2",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSources(
                whalerein_proto::ListSources {},
            )),
        },
    )
    .await;
    let response_payload::Payload::SourceCatalog(catalog) = catalog.payload.unwrap() else {
        panic!("expected a source catalog");
    };
    assert!(
        catalog.visibility_generation > first_generation,
        "toggling any instance must advance the catalog generation: {} -> {}",
        first_generation,
        catalog.visibility_generation
    );
}

#[tokio::test]
async fn source_catalog_generation_advances_for_each_checked_set_and_incarnation_change() {
    use crate::synthetic::{session, SyntheticInstanceSpec};

    async fn catalog(
        router: &HostRouter,
        device: &mut Device,
        request_id: &str,
    ) -> (u64, Vec<whalerein_proto::SourceInstance>) {
        let response = query(
            router,
            device,
            request_id,
            RequestPayload {
                payload: Some(request_payload::Payload::ListSources(
                    whalerein_proto::ListSources {},
                )),
            },
        )
        .await;
        let response_payload::Payload::SourceCatalog(catalog) = response.payload.unwrap() else {
            panic!("expected a source catalog");
        };
        (catalog.visibility_generation, catalog.instances)
    }

    let checked_ids = |instances: &[whalerein_proto::SourceInstance]| -> Vec<String> {
        instances
            .iter()
            .filter(|instance| instance.checked)
            .map(|instance| instance.agent_id.clone())
            .collect()
    };

    let (hub, router, mut device) = fixture().await;
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new("reg-order-a", "A", "fp-order-a", crate::StoreKind::Isolated)
            .with_session(session("native-a", "A", true, true, None)),
        SyntheticInstanceSpec::new("reg-order-b", "B", "fp-order-b", crate::StoreKind::Isolated)
            .with_session(session("native-b", "B", true, true, None)),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let mut agents = Vec::new();
    for registration in ["reg-order-a", "reg-order-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
        agents.push(instance.public_id);
    }
    let (agent_a, agent_b) = (agents[0].clone(), agents[1].clone());
    establish(&router, &mut device).await;

    let (mut generation, instances) = catalog(&router, &mut device, "q-order-init").await;
    assert_eq!(checked_ids(&instances).len(), 2);

    // Advance A well past B's initial generation, then change B. A higher
    // sibling generation must not mask B's independent checked-set change.
    // Disabled agents remain visible as metadata-only entries with zero sessions.
    hub.set_checked(&agent_a, false).unwrap();
    let (next, instances) = catalog(&router, &mut device, "q-order-a-off").await;
    assert!(
        next > generation,
        "unchecking A must advance the catalog generation: {generation} -> {next}"
    );
    assert_eq!(checked_ids(&instances), vec![agent_b.clone()]);
    let disabled_a = instances
        .iter()
        .find(|instance| instance.agent_id == agent_a)
        .expect("disabled A metadata");
    assert!(!disabled_a.checked);
    assert_eq!(
        disabled_a.availability,
        whalerein_proto::SourceAvailability::Disabled as i32
    );
    assert_eq!(disabled_a.sessions, 0);
    generation = next;

    hub.set_checked(&agent_a, true).unwrap();
    let (next, instances) = catalog(&router, &mut device, "q-order-a-on").await;
    assert!(
        next > generation,
        "checking A must advance the catalog generation: {generation} -> {next}"
    );
    assert_eq!(checked_ids(&instances).len(), 2);
    generation = next;

    hub.set_checked(&agent_b, false).unwrap();
    let (next, instances) = catalog(&router, &mut device, "q-order-b-off").await;
    assert!(
        next > generation,
        "unchecking B must advance the catalog generation even when A is newer: {generation} -> {next}"
    );
    assert_eq!(checked_ids(&instances), vec![agent_a.clone()]);
    generation = next;

    hub.set_checked(&agent_b, true).unwrap();
    let (next, instances) = catalog(&router, &mut device, "q-order-b-on").await;
    assert!(
        next > generation,
        "checking B must advance the catalog generation even when A is newer: {generation} -> {next}"
    );
    assert_eq!(instances.len(), 2);
    generation = next;

    // A new incarnation for the checked Agent changes what the catalog names
    // as its current instance and must advance the generation as well.
    adapter.set_incarnation("reg-order-b", "inc-2");
    let candidate = adapter.candidate("reg-order-b").unwrap();
    let reborn = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    assert_eq!(reborn.public_id, agent_b);
    let (next, _) = catalog(&router, &mut device, "q-order-reborn").await;
    assert!(
        next > generation,
        "a checked Agent's incarnation change must advance the catalog generation: {generation} -> {next}"
    );
}

#[tokio::test]
async fn source_catalog_rows_and_generation_are_read_as_one_snapshot() {
    use crate::synthetic::SyntheticInstanceSpec;
    use std::sync::mpsc;
    use std::time::Duration;

    let (hub, _router, _device) = fixture().await;
    let authority = AuthorityId::cloud("acct", "ws").unwrap();
    let adapter = Arc::new(SyntheticAdapter::new(vec![
        SyntheticInstanceSpec::new(
            "reg-snapshot-a",
            "A",
            "fp-snapshot-a",
            crate::StoreKind::Isolated,
        ),
        SyntheticInstanceSpec::new(
            "reg-snapshot-b",
            "B",
            "fp-snapshot-b",
            crate::StoreKind::Isolated,
        ),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let mut agents = Vec::new();
    for registration in ["reg-snapshot-a", "reg-snapshot-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        agents.push(instance.public_id);
    }
    let (agent_a, agent_b) = (agents[0].clone(), agents[1].clone());
    hub.set_checked(&agent_a, true).unwrap();
    let device = DeviceId::parse(PHONE).unwrap();
    let initial = hub.catalog(&device).expect("initial catalog");
    assert_eq!(
        initial.visibility_generation,
        hub.store().catalog_generation(authority.as_str()).unwrap()
    );
    assert_eq!(
        initial
            .instances
            .iter()
            .map(|instance| instance.public_id.as_str())
            .collect::<Vec<_>>(),
        vec![agent_a.as_str()]
    );

    // A second connection commits while the catalog request is paused between
    // reading its rows and reading the authority generation. This is the same
    // interleaving as a concurrent `set_checked`, `bump_instance_generation` or
    // `set_instance_availability` from another writer.
    let writer = crate::Store::open(hub.store().path()).expect("second store connection");
    let (entered_tx, entered_rx) = mpsc::channel();
    let (release_tx, release_rx) = mpsc::channel();
    let entered_hook = Arc::new(std::sync::Mutex::new(entered_tx));
    let release_hook = Arc::new(std::sync::Mutex::new(release_rx));
    hub.store().set_catalog_read_hook(Some(Arc::new(move || {
        entered_hook
            .lock()
            .unwrap()
            .send(())
            .expect("signal paused catalog read");
        release_hook
            .lock()
            .unwrap()
            .recv_timeout(Duration::from_secs(10))
            .expect("release paused catalog read");
    })));
    let reader_hub = hub.clone();
    let reader_device = device.clone();
    let reader = std::thread::spawn(move || reader_hub.catalog(&reader_device));
    entered_rx
        .recv_timeout(Duration::from_secs(10))
        .expect("catalog paused after reading its rows");
    writer
        .set_instance_checked(
            authority.as_str(),
            &agent_b,
            true,
            crate::util::now_unix_ms(),
        )
        .expect("writer checks B");
    let newer_generation = writer
        .catalog_generation(authority.as_str())
        .expect("new generation");
    assert!(newer_generation > initial.visibility_generation);
    release_tx.send(()).expect("release catalog read");
    let overlapped = reader
        .join()
        .expect("catalog thread")
        .expect("overlapped catalog");
    hub.store().set_catalog_read_hook(None);

    let overlapped_agents: Vec<&str> = overlapped
        .instances
        .iter()
        .map(|instance| instance.public_id.as_str())
        .collect();
    let before = overlapped.visibility_generation == initial.visibility_generation
        && overlapped_agents == vec![agent_a.as_str()];
    let after = overlapped.visibility_generation == newer_generation
        && overlapped_agents == vec![agent_a.as_str(), agent_b.as_str()];
    assert!(
        before || after,
        "catalog rows and generation must come from one commit: expected `{{A}}@{}` or `{{A,B}}@{}`, observed `{:?}@{}`",
        initial.visibility_generation,
        newer_generation,
        overlapped_agents,
        overlapped.visibility_generation,
    );

    // A fresh request after the writer commits converges on the newer state.
    let converged = hub.catalog(&device).expect("converged catalog");
    assert_eq!(converged.visibility_generation, newer_generation);
    assert_eq!(
        converged
            .instances
            .iter()
            .map(|instance| instance.public_id.as_str())
            .collect::<Vec<_>>(),
        vec![agent_a.as_str(), agent_b.as_str()]
    );
}

/// The relay harness has no app runtime to start `HealthServer`, so the router
/// must own the same documented loopback `/metrics` surface itself.
#[tokio::test]
async fn host_router_serves_metrics_on_the_documented_addr() {
    use crate::observe::health::test_support::{MetricsAddrEnv, METRICS_ADDR_LOCK};
    use crate::observe::metrics::HubMetrics;
    use std::net::{Ipv4Addr, SocketAddr};
    use tokio::net::TcpListener;

    let _lock = METRICS_ADDR_LOCK.lock().await;
    // Reserve a free loopback port, then release it so the router binds the
    // exact fixed port the attachment e2e stack configures.
    let reserved = TcpListener::bind((Ipv4Addr::LOCALHOST, 0))
        .await
        .expect("reserve a loopback port");
    let port = reserved.local_addr().unwrap().port();
    drop(reserved);
    let _env = MetricsAddrEnv::set(Some(&format!("127.0.0.1:{port}")));

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::standalone("metrics-test").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = Arc::new(HostRouter::new(hub, "host-1", HostIdentity::generate()));
    router.attachment_metrics().cache_hit();

    let server = router
        .start_metrics_server(Arc::new(HubMetrics::new()))
        .await
        .expect("listener starts")
        .expect("a configured address starts a listener");
    assert_eq!(
        server.local_addr(),
        SocketAddr::from((Ipv4Addr::LOCALHOST, port)),
        "WHALEREIN_HUB_METRICS_ADDR must pin the documented loopback port"
    );

    let mut stream = tokio::net::TcpStream::connect(server.local_addr())
        .await
        .expect("connect to the metrics listener");
    stream
        .write_all(b"GET /metrics HTTP/1.1\r\nHost: localhost\r\nConnection: close\r\n\r\n")
        .await
        .expect("request writes");
    let mut response = String::new();
    stream
        .read_to_string(&mut response)
        .await
        .expect("response reads");
    assert!(response.starts_with("HTTP/1.1 200 OK"), "{response}");
    let body = response
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default();
    for expected in [
        "whalerein_hub_attachment_cache_hits_total 1",
        "whalerein_hub_attachment_verify_total{result=\"found\"}",
        "whalerein_hub_uptime_seconds",
        "whalerein_hub_cloud_state",
    ] {
        assert!(body.contains(expected), "missing {expected} in {body}");
    }

    server.shutdown().await;
}

/// A configured public address must fail the listener, never bind publicly.
#[tokio::test]
async fn host_router_rejects_a_non_loopback_metrics_addr() {
    use crate::observe::health::test_support::{MetricsAddrEnv, METRICS_ADDR_LOCK};
    use crate::observe::metrics::HubMetrics;

    let _lock = METRICS_ADDR_LOCK.lock().await;
    let _env = MetricsAddrEnv::set(Some("0.0.0.0:0"));

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    let router = Arc::new(HostRouter::new(hub, "host-1", HostIdentity::generate()));
    let error = router
        .start_metrics_server(Arc::new(HubMetrics::new()))
        .await
        .err()
        .expect("a public bind is rejected");
    assert_eq!(error.kind(), std::io::ErrorKind::InvalidInput);
}

#[tokio::test]
async fn self_status_reveals_a_retained_grant_only_after_hybrid_authentication() {
    use whalerein_proto::{SelfStatus, SelfStatusRequest};

    let (hub, router, device) = fixture().await;
    assert!(hub.revoke_grant(&device.grant_id, "fixture").unwrap());
    let identity = IdentitySeed::try_from(device.private.as_slice())
        .unwrap()
        .signing_identity();
    let challenge = vec![23; 32];
    let prologue =
        whalerein_crypto::self_status_prologue(router.host_id(), &device.id, &device.grant_id);
    let (initiator, msg1) =
        Initiator::start(&prologue, &challenge, &EphemeralSeed::generate().unwrap()).unwrap();
    let mut exchange = SelfStatusRequest {
        grant_id: device.grant_id.clone(),
        challenge: challenge.clone(),
        device_id: device.id.clone(),
        handshake_frame: msg1,
        finish: false,
    };
    let reply = router
        .handle(request(
            "status-1",
            RequestKind::SelfStatus,
            &device,
            exchange.encode_to_vec(),
        ))
        .await
        .unwrap();
    let msg2 = SelfStatus::decode(reply.result_body.as_slice()).unwrap();
    assert_eq!(msg2.revoked_at_unix_ms, 0);
    assert!(!msg2.active);
    let host = initiator.receive(&msg2.handshake_frame).unwrap();
    let (session, msg3) = host.finish(&router.fingerprint(), &identity, &[]).unwrap();
    exchange.finish = true;
    exchange.handshake_frame = msg3;
    let reply = router
        .handle(request(
            "status-3",
            RequestKind::SelfStatus,
            &device,
            exchange.encode_to_vec(),
        ))
        .await
        .unwrap();
    let response = SelfStatus::decode(reply.result_body.as_slice()).unwrap();
    let encrypted = EncryptedFrame::decode(response.handshake_frame.as_slice()).unwrap();
    let channel = whalerein_crypto::SecureChannel::new(
        whalerein_crypto::ChannelRole::Device,
        hex::encode(&challenge),
        session.keys,
    );
    let plain = channel
        .open(b"whalerein/v1/self-status/result", &encrypted)
        .unwrap();
    let status = SelfStatus::decode(plain.as_slice()).unwrap();
    assert_eq!(status.grant_id, device.grant_id);
    assert_eq!(status.challenge, challenge);
    assert!(!status.active);
    assert!(status.revoked_at_unix_ms > 0);
    let repeated = router
        .handle(request(
            "status-replay",
            RequestKind::SelfStatus,
            &device,
            exchange.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        repeated.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
}

#[tokio::test]
async fn hybrid_channel_rejects_empty_grants_and_unsupported_versions_before_pending_state() {
    let (_hub, router, mut device) = fixture().await;
    device.begin(router.host_id());
    device.grant_id.clear();
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let empty = router
        .handle(request(
            "no-grant",
            RequestKind::Handshake,
            &device,
            hello.clone(),
        ))
        .await
        .unwrap();
    assert_eq!(
        empty.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    assert!(router.pending.lock().unwrap().is_empty());

    for version in [0, 2, 3, u32::MAX] {
        let mut old = request(
            "unsupported",
            RequestKind::Handshake,
            &device,
            hello.clone(),
        );
        old.protocol_version = version;
        let result = router.handle(old).await.unwrap();
        assert_eq!(
            result.error_code,
            whalerein_proto::ErrorCode::ProtocolVersionIncompatible as i32,
        );
        assert!(router.pending.lock().unwrap().is_empty());
    }
}

#[tokio::test]
async fn remote_wait_routes_read_state_and_each_native_outcome() {
    for (running, pending_input, reason) in [
        (false, vec![], whalerein_proto::WaitReason::WaitIdle),
        (true, vec![], whalerein_proto::WaitReason::WaitTimeout),
        (
            true,
            vec![
                crate::WaitInput::Approval,
                crate::WaitInput::Question,
                crate::WaitInput::Other,
            ],
            whalerein_proto::WaitReason::WaitInputRequired,
        ),
    ] {
        let (hub, router, mut device) = fixture().await;
        let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
            crate::synthetic::SyntheticInstanceSpec::new(
                "reg-wait",
                "Wait",
                "fp-wait",
                crate::StoreKind::Isolated,
            )
            .with_session(crate::synthetic::session(
                "native-wait",
                "Wait",
                true,
                true,
                None,
            ))
            .with_wait_state(crate::WaitState {
                active: true,
                running,
                queue_available: true,
                pending_input: pending_input.clone(),
            }),
        ]));
        let candidate = adapter.candidate("reg-wait").unwrap();
        hub.register_adapter(adapter).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
        establish(&router, &mut device).await;
        let session = only_session(&router, &mut device).await;

        let request = |timeout_ms| RequestPayload {
            payload: Some(request_payload::Payload::WaitSession(
                whalerein_proto::WaitSession {
                    session_id: session.clone(),
                    wait_id: "test-wait".into(),
                    timeout_ms,
                },
            )),
        };
        let invalid = query_host(&router, &mut device, "bad-wait", request(0)).await;
        assert_eq!(
            invalid.error_code,
            whalerein_proto::ErrorCode::InvalidArgument as i32
        );
        let missing = query_host(
            &router,
            &mut device,
            "missing-wait-state",
            RequestPayload {
                payload: Some(request_payload::Payload::ReadWaitState(
                    whalerein_proto::ReadWaitState {
                        session_id: crate::PublicSessionId::generate().as_str().into(),
                    },
                )),
            },
        )
        .await;
        assert_eq!(
            missing.error_code,
            whalerein_proto::ErrorCode::NotFound as i32
        );
        let result = query(&router, &mut device, "valid-wait", request(5)).await;
        let Some(response_payload::Payload::SessionWaitResult(result)) = result.payload else {
            panic!("wait observation");
        };
        assert_eq!(result.wait_id, "test-wait");
        assert_eq!(result.session_id, session);
        assert_eq!(result.reason, reason as i32);
        let state = result.state.unwrap();
        assert!(state.active && state.queue_available);
        assert_eq!(state.running, running);
        assert_eq!(state.pending_input.len(), pending_input.len());
        let passive = query(
            &router,
            &mut device,
            "wait-state",
            RequestPayload {
                payload: Some(request_payload::Payload::ReadWaitState(
                    whalerein_proto::ReadWaitState {
                        session_id: session.clone(),
                    },
                )),
            },
        )
        .await;
        let Some(response_payload::Payload::SessionWaitStateResult(passive)) = passive.payload
        else {
            panic!("wait state");
        };
        assert_eq!(passive.session_id, session);
        assert_eq!(passive.state.unwrap(), state);
        let cancel = query(
            &router,
            &mut device,
            "cancel-after-completion",
            RequestPayload {
                payload: Some(request_payload::Payload::CancelSessionWait(
                    whalerein_proto::CancelSessionWait {
                        session_id: session.clone(),
                        wait_id: "test-wait".into(),
                    },
                )),
            },
        )
        .await;
        assert!(cancel.payload.is_none());

        if reason == whalerein_proto::WaitReason::WaitTimeout {
            let wait = whalerein_proto::WaitSession {
                session_id: session,
                wait_id: "channel-replaced".into(),
                timeout_ms: 20,
            };
            let request = HostRequest {
                channel_id: device.channel_id.clone(),
                device_id: device.id.clone(),
                expires_at_unix_ms: crate::util::now_unix_ms() + 1_000,
                ..Default::default()
            };
            let device_id = DeviceId::parse(PHONE).unwrap();
            let replace = async {
                tokio::task::yield_now().await;
                router.close_channel_for_test(&device.channel_id);
            };
            let (result, ()) =
                tokio::join!(router.wait_session(&request, &device_id, wait), replace);
            assert_eq!(result.unwrap_err().0, ErrorCode::ChannelReplaced);
        }
    }
}

#[tokio::test]
async fn close_device_connection_and_reset_connection_cancel_active_waits() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-wait-cancel",
            "Wait Cancel",
            "fp-wait-cancel",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session(
            "native-wait-cancel",
            "Wait Cancel",
            true,
            true,
            None,
        ))
        .with_wait_state(crate::WaitState {
            active: true,
            running: true,
            queue_available: true,
            pending_input: Vec::new(),
        }),
    ]));
    let candidate = adapter.candidate("reg-wait-cancel").unwrap();
    hub.register_adapter(adapter).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let device_id = DeviceId::parse(PHONE).unwrap();

    // reset_connection (fence_connection) must cancel all active waits immediately.
    let wait2 = whalerein_proto::WaitSession {
        session_id: session,
        wait_id: "wait-reset-conn".into(),
        timeout_ms: 10_000,
    };
    let request2 = HostRequest {
        channel_id: device.channel_id.clone(),
        device_id: device.id.clone(),
        connection_ref: "conn-2".into(),
        expires_at_unix_ms: crate::util::now_unix_ms() + 10_000,
        ..Default::default()
    };
    let reset_task = async {
        tokio::time::sleep(Duration::from_millis(30)).await;
        router.reset_connection();
    };
    let (result2, ()) = tokio::time::timeout(Duration::from_millis(500), async {
        tokio::join!(
            router.wait_session(&request2, &device_id, wait2),
            reset_task
        )
    })
    .await
    .expect("reset_connection must cancel active wait immediately");
    assert_eq!(result2.unwrap_err().0, ErrorCode::ChannelReplaced);
}

#[tokio::test]
async fn native_wait_failures_are_sealed_without_revoking_the_device() {
    assert_sealed_wait_failure(
        || crate::AdapterError::Unauthorized,
        ErrorCode::Unauthorized,
        "source authorization failed",
    )
    .await;
    assert_sealed_wait_failure(
        || crate::AdapterError::ResponseTooLarge,
        ErrorCode::PayloadTooLarge,
        "source response exceeds the transport budget",
    )
    .await;
}

async fn assert_sealed_wait_failure(
    error: fn() -> crate::AdapterError,
    expected_code: ErrorCode,
    expected_detail: &str,
) {
    let (hub, router, mut device) = fixture().await;
    let mut source = crate::synthetic::SyntheticInstanceSpec::new(
        "restricted",
        "Restricted",
        "restricted",
        crate::StoreKind::Isolated,
    )
    .with_session(crate::synthetic::session(
        "native-restricted",
        "Restricted",
        true,
        true,
        None,
    ))
    .with_wait_state(crate::WaitState {
        active: true,
        running: true,
        queue_available: false,
        pending_input: Vec::new(),
    });
    source.wait_error = Some(error);
    let adapter = Arc::new(SyntheticAdapter::new(vec![source]));
    let candidate = adapter.candidate("restricted").unwrap();
    hub.register_adapter(adapter).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    for payload in [
        request_payload::Payload::ReadWaitState(whalerein_proto::ReadWaitState {
            session_id: session.clone(),
        }),
        request_payload::Payload::WaitSession(whalerein_proto::WaitSession {
            session_id: session.clone(),
            wait_id: "native-denial".into(),
            timeout_ms: 50,
        }),
    ] {
        let response = query(
            &router,
            &mut device,
            "native-denial",
            RequestPayload {
                payload: Some(payload),
            },
        )
        .await;
        assert_eq!(response.error_code, expected_code as i32);
        assert_eq!(response.error_detail, expected_detail);
        assert!(response.payload.is_none());
    }

    assert_eq!(only_session(&router, &mut device).await, session);
    let invalid = query_host(
        &router,
        &mut device,
        "invalid-wait-id",
        RequestPayload {
            payload: Some(request_payload::Payload::WaitSession(
                whalerein_proto::WaitSession {
                    session_id: session,
                    wait_id: String::new(),
                    timeout_ms: 50,
                },
            )),
        },
    )
    .await;
    assert_eq!(invalid.error_code, ErrorCode::InvalidArgument as i32);
}

#[tokio::test]
async fn wait_rejects_expired_requests_and_sources_without_the_wait_capability() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "observation-without-wait").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let wait = whalerein_proto::WaitSession {
        session_id: session,
        wait_id: "wait".into(),
        timeout_ms: 20,
    };
    let denied = query_host(
        &router,
        &mut device,
        "unsupported-wait",
        RequestPayload {
            payload: Some(request_payload::Payload::WaitSession(wait.clone())),
        },
    )
    .await;
    assert_eq!(denied.error_code, ErrorCode::UnsupportedCapability as i32);

    // A query can cross its deadline after the outer frame passes admission.
    let expired = HostRequest {
        expires_at_unix_ms: crate::util::now_unix_ms() - 1,
        ..Default::default()
    };
    let device = DeviceId::parse(PHONE).unwrap();
    let error = router
        .wait_session(&expired, &device, wait)
        .await
        .unwrap_err();
    assert_eq!(error.0, ErrorCode::Expired);
}

#[tokio::test]
async fn native_question_batch_views_guard_a_single_recoverable_answer() {
    use whalerein_proto::{
        AnswerQuestion, GetCommandResult, GetQuestion, ListQuestions, QuestionAnswerItem,
        QuestionPhase,
    };

    let (hub, router, mut device) = fixture().await;
    let adapter = attach_question_fixture(&hub, question_batch_fixture()).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let list = |cursor: &str| RequestPayload {
        payload: Some(request_payload::Payload::ListQuestions(ListQuestions {
            session_id: session.clone(),
            cursor: cursor.into(),
        })),
    };
    let response = query(&router, &mut device, "batch-list", list("")).await;
    let Some(response_payload::Payload::QuestionPage(page)) = response.payload else {
        panic!("native batch collection");
    };
    assert_eq!(page.stamp.as_ref().unwrap().revision, 3);
    let [batch] = page.batches.as_slice() else {
        panic!("one batch expected")
    };
    assert_eq!(batch.phase, QuestionPhase::QuestionContinued as i32);
    assert_eq!(batch.source_epoch, "broker");
    assert_ne!(batch.digest, b"native-guard");
    assert_eq!(batch.questions.len(), 2);
    assert_eq!(
        batch.questions[0].options[0].description.as_deref(),
        Some("First option")
    );
    let display = batch.questions[0]
        .intent
        .as_ref()
        .unwrap()
        .display
        .as_ref()
        .unwrap();
    assert_eq!(
        display.question.as_ref().unwrap().translations["en"],
        "Display"
    );

    let ready = query(
        &router,
        &mut device,
        "batch-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::WatchSession(
                whalerein_proto::WatchSession {
                    session_id: session.clone(),
                    interests: Some(whalerein_proto::ObservationInterests {
                        questions: true,
                        conversation: false,
                    }),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::WatchReady(ready)) = ready.payload else {
        panic!("question watch");
    };
    assert_eq!(ready.questions.unwrap().stamp, page.stamp);
    let get = |id: String| RequestPayload {
        payload: Some(request_payload::Payload::GetQuestion(GetQuestion {
            session_id: session.clone(),
            batch_id: id,
        })),
    };
    let response = query(
        &router,
        &mut device,
        "batch-get",
        get(batch.batch_id.clone()),
    )
    .await;
    assert_eq!(
        response.payload,
        Some(response_payload::Payload::QuestionBatch(batch.clone()))
    );
    let missing = query_host(&router, &mut device, "batch-missing", get("00".repeat(16))).await;
    assert_eq!(missing.error_code, ErrorCode::NotFound as i32);
    let invalid = query_host(&router, &mut device, "batch-cursor", list("bad")).await;
    assert_eq!(invalid.error_code, ErrorCode::InvalidArgument as i32);

    let answer = AnswerQuestion {
        session_id: session.clone(),
        batch_id: batch.batch_id.clone(),
        source_epoch: batch.source_epoch.clone(),
        expected_version: batch.version,
        expected_digest: batch.digest.clone(),
        expected_phase: batch.phase,
        answers: vec![
            QuestionAnswerItem {
                id: "second".into(),
                selected: vec!["B".into(), "A".into()],
                custom: None,
            },
            QuestionAnswerItem {
                id: "first".into(),
                selected: vec!["One".into()],
                custom: None,
            },
        ],
    };
    let submit = |answer| RequestPayload {
        payload: Some(request_payload::Payload::AnswerQuestion(answer)),
    };
    let bad_guard = AnswerQuestion {
        expected_digest: vec![0; 32],
        ..answer.clone()
    };
    let bad_guard = query_host(&router, &mut device, "batch-bad-guard", submit(bad_guard)).await;
    assert_eq!(bad_guard.error_code, ErrorCode::Conflict as i32);
    let incomplete = AnswerQuestion {
        answers: answer.answers[..1].to_vec(),
        ..answer.clone()
    };
    let incomplete = query_host(&router, &mut device, "batch-incomplete", submit(incomplete)).await;
    assert_eq!(incomplete.error_code, ErrorCode::InvalidArgument as i32);

    let malformed = AnswerQuestion {
        expected_phase: QuestionPhase::QuestionSettled as i32,
        ..answer.clone()
    };
    let failure = query_host(&router, &mut device, "batch-phase", submit(malformed)).await;
    assert_eq!(failure.error_code, ErrorCode::InvalidArgument as i32);
    let unrelated = AnswerQuestion {
        batch_id: "00".repeat(16),
        ..answer.clone()
    };
    let failure = query_host(&router, &mut device, "batch-unrelated", submit(unrelated)).await;
    assert_eq!(failure.error_code, ErrorCode::Conflict as i32);
    let mut expired = answer.clone();
    expired.answers[0].selected = vec!["expired".into()];
    let failure = query_host(
        &router,
        &mut device,
        "batch-native-expired",
        submit(expired),
    )
    .await;
    assert_eq!(failure.error_code, ErrorCode::Expired as i32);
    let mut transport = answer.clone();
    transport.answers[0].selected = vec!["transport".into()];
    let failure = query_host(
        &router,
        &mut device,
        "batch-native-transport",
        submit(transport),
    )
    .await;
    assert_eq!(failure.error_code, ErrorCode::Unavailable as i32);
    let response = query(&router, &mut device, "batch-answer", submit(answer)).await;
    let Some(response_payload::Payload::QuestionReceipt(receipt)) = response.payload else {
        panic!("admission receipt");
    };
    assert_eq!(receipt.batch_id, batch.batch_id);
    assert_eq!(receipt.phase, QuestionPhase::QuestionReplyQueued as i32);
    let recovered = query(
        &router,
        &mut device,
        "batch-recover",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                GetCommandResult {
                    command_id: "batch-answer".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result");
    };
    assert!(result.found);
    let restored = ResponsePayload::decode(result.result_payload.as_slice()).unwrap();
    assert_eq!(
        restored.payload,
        Some(response_payload::Payload::QuestionReceipt(receipt))
    );
    let check = query(
        &router,
        &mut device,
        "batch-refresh-watch",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::VersionChecks(checks)) = check.payload else {
        panic!("watch version check");
    };
    let [check] = checks.checks.as_slice() else {
        panic!("expected a scoped watch")
    };
    assert_eq!(check.watch_id, ready.watch_id);
    let stamp = check.questions.as_ref().unwrap().stamp.as_ref().unwrap();
    assert_eq!(stamp.observation_epoch, "inventory");
    assert_eq!(stamp.revision, 4);
    assert_eq!(adapter.answer_count("batch"), 1);
}

#[tokio::test]
async fn native_question_pages_keep_whole_batches_and_one_observation_stamp() {
    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    let inventory = source.question_inventory.as_mut().unwrap();
    let mut oversized = inventory.batches[0].clone();
    oversized.native_id = "next-native-batch".into();
    oversized.questions[0].question = "x".repeat(33 * 1024);
    let mut last = inventory.batches[0].clone();
    last.native_id = "last-native-batch".into();
    inventory.batches.extend([oversized, last]);
    attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let list = |cursor| RequestPayload {
        payload: Some(request_payload::Payload::ListQuestions(
            whalerein_proto::ListQuestions {
                session_id: session.clone(),
                cursor,
            },
        )),
    };
    let mut cursor = String::new();
    let mut seen = std::collections::HashSet::new();
    for index in 0..3 {
        let response = query(
            &router,
            &mut device,
            &format!("question-page-{index}"),
            list(cursor),
        )
        .await;
        let Some(response_payload::Payload::QuestionPage(page)) = response.payload else {
            panic!("expected a question page");
        };
        let [batch] = page.batches.as_slice() else {
            panic!("a large batch should occupy its own page");
        };
        assert!(seen.insert(batch.batch_id.clone()));
        assert_eq!(batch.questions.len(), 2);
        assert_eq!(batch.questions[0].question.len() > 32 * 1024, index == 1);
        assert_eq!(page.stamp.unwrap().revision, 3);
        assert_eq!(page.complete, index == 2);
        assert_eq!(page.next_cursor.is_empty(), index == 2);
        cursor = page.next_cursor;
    }
}

#[tokio::test]
async fn deferred_question_pages_keep_a_guard_for_detail_over_the_relay_budget() {
    use crate::question::{NativeQuestionContent, QUESTION_DETAIL_BYTES};
    use whalerein_proto::{AnswerQuestion, GetQuestion, ListQuestions};

    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    let inventory = source.question_inventory.as_mut().unwrap();
    let mut oversized = inventory.batches[0].clone();
    oversized.native_id = "question-over-budget".into();
    oversized.deferred_content = Some(NativeQuestionContent {
        serialized_bytes: QUESTION_DETAIL_BYTES + 100,
        minimum_wire_bytes: QUESTION_DETAIL_BYTES + 1,
    });
    inventory.batches[0].deferred_content = Some(NativeQuestionContent {
        serialized_bytes: 1024,
        minimum_wire_bytes: 8,
    });
    inventory.batches.push(oversized);
    let adapter = attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let response = query(
        &router,
        &mut device,
        "question-deferred-page",
        RequestPayload {
            payload: Some(request_payload::Payload::ListQuestions(ListQuestions {
                session_id: session.clone(),
                cursor: String::new(),
            })),
        },
    )
    .await;
    let Some(response_payload::Payload::QuestionPage(page)) = response.payload else {
        panic!("expected a question page");
    };
    let [readable, unavailable] = page.batches.as_slice() else {
        panic!("one readable batch and one summary expected");
    };
    assert_eq!(readable.questions.len(), 2);
    assert!(readable.answerable && !readable.content_unavailable);
    assert!(unavailable.content_unavailable && !unavailable.answerable);
    assert!(unavailable.questions.is_empty());
    let response = query(
        &router,
        &mut device,
        "question-deferred-get",
        RequestPayload {
            payload: Some(request_payload::Payload::GetQuestion(GetQuestion {
                session_id: session.clone(),
                batch_id: unavailable.batch_id.clone(),
            })),
        },
    )
    .await;
    assert_eq!(
        response.payload,
        Some(response_payload::Payload::QuestionBatch(
            unavailable.clone()
        ))
    );
    let result = query_host(
        &router,
        &mut device,
        "question-deferred-answer",
        RequestPayload {
            payload: Some(request_payload::Payload::AnswerQuestion(AnswerQuestion {
                session_id: session,
                batch_id: unavailable.batch_id.clone(),
                source_epoch: unavailable.source_epoch.clone(),
                expected_version: unavailable.version,
                expected_digest: unavailable.digest.clone(),
                expected_phase: unavailable.phase,
                answers: Vec::new(),
            })),
        },
    )
    .await;
    assert_eq!(result.error_code, ErrorCode::PayloadTooLarge as i32);
    assert_eq!(adapter.answer_count("batch"), 0);
}

fn question_batch_fixture() -> crate::synthetic::SyntheticInstanceSpec {
    use crate::question::{
        NativeQuestionBatch, NativeQuestionInventory, NativeQuestionPhase, QuestionInventoryStamp,
    };
    let mut source = crate::synthetic::SyntheticInstanceSpec::new(
        "batch",
        "Batch",
        "batch",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(crate::synthetic::session(
        "native-batch",
        "Batch",
        true,
        true,
        None,
    ));
    let items = serde_json::from_value(serde_json::json!([
        {
            "id": "first", "question": "Pick one", "detail": "Fixture detail", "header": "Fixture header",
            "options": [{"label": "One", "description": "First option"}], "multiSelect": false,
            "intent": {"kind": "approval", "approve": "One", "reject": "No",
                "subject": {"name":"Fixture","icon":"local"},
                "display":{"question":{"en":"Display"}, "detail":{"en":"Detail"}, "approve":{"en":"Approve"}}}
        },
        {"id": "second", "question": "Pick two", "multiSelect": true, "options":[{"label":"A"},{"label":"B"}]}
    ])).unwrap();
    source.question_inventory = Some(NativeQuestionInventory {
        stamp: QuestionInventoryStamp {
            observation_epoch: "inventory".into(),
            revision: 3,
        },
        batches: vec![NativeQuestionBatch {
            native_id: "actual-native-batch".into(),
            session: crate::NativeSessionId("native-batch".into()),
            source_epoch: "broker".into(),
            native_guard: "native-guard".into(),
            version: 1,
            phase: NativeQuestionPhase::Continued,
            answerable: true,
            questions: items,
            deferred_content: None,
        }],
    });
    source
}

async fn attach_question_fixture(
    hub: &Hub,
    source: crate::synthetic::SyntheticInstanceSpec,
) -> Arc<SyntheticAdapter> {
    let adapter = Arc::new(SyntheticAdapter::new(vec![source]));
    let candidate = adapter.candidate("batch").unwrap();
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    adapter
}

#[tokio::test]
async fn a_revocation_during_native_question_resolution_prevents_mutation() {
    use crate::question::{BatchAnswer, BatchAnswerItem, NativeQuestionPhase};
    let (hub, router, mut device) = fixture().await;
    let gate = crate::Gate::new();
    let mut source = question_batch_fixture();
    source.read_gate = Some(gate.clone());
    let adapter = attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session =
        crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    gate.release();
    let view = hub
        .read_question_inventory(&device_id, &session)
        .await
        .unwrap()
        .unwrap();
    gate.wait_entered().await;
    let batch = &view.inventory.batches[0];
    let operation = crate::RoutedOperation {
        operation_id: "revoke-during-answer".into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(session),
        kind: crate::OperationKind::AnswerQuestion,
        payload: crate::OperationPayload::BatchQuestion(BatchAnswer {
            batch_id: view.batch_id(batch),
            source_epoch: batch.source_epoch.clone(),
            version: batch.version,
            digest: crate::router::question_guard(batch),
            phase: NativeQuestionPhase::Continued,
            answers: vec![
                BatchAnswerItem {
                    id: "second".into(),
                    selected: vec!["B".into()],
                    custom: None,
                },
                BatchAnswerItem {
                    id: "first".into(),
                    selected: vec!["One".into()],
                    custom: None,
                },
            ],
        }),
        deadline_ms: 30_000,
    };
    let dispatch = hub.dispatch(&device_id, operation);
    let revoke = async {
        gate.wait_entered().await;
        assert!(hub.revoke_grant(&device.grant_id, "fixture").unwrap());
        gate.release();
    };
    let (result, ()) = tokio::join!(dispatch, revoke);
    assert_eq!(result.unwrap().detail.as_deref(), Some("stale_target"));
    assert_eq!(adapter.answer_count("batch"), 0);
}

#[tokio::test]
async fn question_inventory_read_keeps_source_errors_and_scope_distinct() {
    use crate::{AdapterError, HubError, NativeSessionId};
    type ReadFailure = (fn() -> AdapterError, fn(HubError) -> bool);
    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    source.question_read_unsupported = true;
    attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session =
        crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    assert!(matches!(
        hub.read_question_inventory(&device_id, &session).await,
        Err(HubError::Unsupported),
    ));

    let unavailable = router.question_descriptor(&device_id, &session).await;
    assert_eq!(
        unavailable.availability,
        whalerein_proto::QuestionAvailability::Unsupported as i32
    );
    assert!(unavailable.stamp.is_none());

    let errors: [ReadFailure; 3] = [
        (
            || AdapterError::Unsupported,
            |error| matches!(error, HubError::Unsupported),
        ),
        (
            || AdapterError::Unauthorized,
            |error| matches!(error, HubError::ScopeDenied),
        ),
        (
            || AdapterError::Transport("fixture source failure".into()),
            |error| matches!(error, HubError::Offline),
        ),
    ];
    for (source_error, matches) in errors {
        let (hub, router, mut device) = fixture().await;
        let mut source = question_batch_fixture();
        source.question_read_error = Some(source_error);
        attach_question_fixture(&hub, source).await;
        establish(&router, &mut device).await;
        let session =
            crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
        let device_id = DeviceId::parse(PHONE).unwrap();
        let error = hub
            .read_question_inventory(&device_id, &session)
            .await
            .err()
            .unwrap();
        let unavailable = matches!(error, HubError::Offline);
        assert!(matches(error));
        if unavailable {
            let descriptor = router.question_descriptor(&device_id, &session).await;
            assert_eq!(
                descriptor.availability,
                whalerein_proto::QuestionAvailability::Unavailable as i32
            );
        }
    }
    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    source.question_inventory.as_mut().unwrap().batches[0].session =
        NativeSessionId("foreign".into());
    attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session =
        crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
    let error = hub
        .read_question_inventory(&DeviceId::parse(PHONE).unwrap(), &session)
        .await
        .err()
        .unwrap();
    assert!(matches!(error, HubError::Adapter(_)));
}

#[tokio::test]
async fn cancelling_a_native_question_answer_requires_the_submitting_grant_and_session() {
    use crate::question::{BatchAnswer, BatchAnswerItem, NativeQuestionPhase};
    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    source.question_inventory.as_mut().unwrap().batches[0].phase = NativeQuestionPhase::Open;
    let held = crate::Gate::new();
    source.execute_gate = Some(held.clone());
    let adapter = attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session =
        crate::PublicSessionId::from_hex(only_session(&router, &mut device).await).unwrap();
    let owner = DeviceId::parse(PHONE).unwrap();
    let other = DeviceId::parse("other-question-device").unwrap();
    let public = Device::new().public;
    hub.admit_cloud_device(
        &other,
        crate::PublicKeyRef::from_public_key(&public),
        Rights::FULL,
    )
    .unwrap();

    let read_only = DeviceId::parse("read-only-question-device").unwrap();
    hub.admit_cloud_device(
        &read_only,
        crate::PublicKeyRef::from_public_key(&public),
        Rights {
            read: true,
            ..Rights::NONE
        },
    )
    .unwrap();
    assert!(matches!(
        hub.cancel_question_answer(&read_only, &session, "held-open-answer"),
        Err(crate::HubError::RightDenied)
    ));
    let malformed = query_host(
        &router,
        &mut device,
        "cancel-empty",
        RequestPayload {
            payload: Some(request_payload::Payload::CancelQuestionAnswer(
                whalerein_proto::CancelQuestionAnswer {
                    session_id: session.as_str().into(),
                    command_id: String::new(),
                },
            )),
        },
    )
    .await;
    assert_eq!(malformed.error_code, ErrorCode::InvalidArgument as i32);

    let view = hub
        .read_question_inventory(&owner, &session)
        .await
        .unwrap()
        .unwrap();
    let batch = &view.inventory.batches[0];
    let operation = crate::RoutedOperation {
        operation_id: "held-open-answer".into(),
        protocol_version: crate::CURRENT_PROTOCOL_VERSION,
        target: crate::OperationTarget::Session(session.clone()),
        kind: crate::OperationKind::AnswerQuestion,
        payload: crate::OperationPayload::BatchQuestion(BatchAnswer {
            batch_id: view.batch_id(batch),
            source_epoch: batch.source_epoch.clone(),
            version: batch.version,
            digest: crate::router::question_guard(batch),
            phase: NativeQuestionPhase::Open,
            answers: vec![
                BatchAnswerItem {
                    id: "second".into(),
                    selected: vec!["B".into()],
                    custom: None,
                },
                BatchAnswerItem {
                    id: "first".into(),
                    selected: vec!["One".into()],
                    custom: None,
                },
            ],
        }),
        deadline_ms: 30_000,
    };
    let dispatch = hub.dispatch(&owner, operation);
    let cancel = async {
        held.wait_entered().await;
        assert!(!hub
            .cancel_question_answer(&other, &session, "held-open-answer")
            .unwrap());
        assert!(!hub
            .cancel_question_answer(
                &owner,
                &crate::PublicSessionId::generate(),
                "held-open-answer"
            )
            .unwrap());
        let response = query(
            &router,
            &mut device,
            "cancel-own-answer",
            RequestPayload {
                payload: Some(request_payload::Payload::CancelQuestionAnswer(
                    whalerein_proto::CancelQuestionAnswer {
                        session_id: session.as_str().into(),
                        command_id: "held-open-answer".into(),
                    },
                )),
            },
        )
        .await;
        assert!(matches!(
            response.payload,
            Some(response_payload::Payload::QuestionCancelReceipt(
                whalerein_proto::QuestionCancelReceipt {
                    cancellation_requested: true
                }
            ))
        ));
        assert!(!hub
            .cancel_question_answer(&owner, &session, "held-open-answer")
            .unwrap());
    };
    let (outcome, ()) = tokio::join!(dispatch, cancel);
    assert_eq!(outcome.unwrap().state, crate::ReceiptState::Unknown);
    assert_eq!(adapter.answer_count("batch"), 0);
}

#[tokio::test]
async fn a_reply_queued_batch_remains_readable_but_cannot_be_answered() {
    use crate::question::NativeQuestionPhase;
    use whalerein_proto::{AnswerQuestion, ListQuestions, QuestionPhase};
    let (hub, router, mut device) = fixture().await;
    let mut source = question_batch_fixture();
    let batch = &mut source.question_inventory.as_mut().unwrap().batches[0];
    batch.phase = NativeQuestionPhase::ReplyQueued;
    batch.answerable = false;
    let adapter = attach_question_fixture(&hub, source).await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let response = query(
        &router,
        &mut device,
        "queued-batch-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListQuestions(ListQuestions {
                session_id: session.clone(),
                cursor: String::new(),
            })),
        },
    )
    .await;
    let Some(response_payload::Payload::QuestionPage(page)) = response.payload else {
        panic!("question inventory");
    };
    let [batch] = page.batches.as_slice() else {
        panic!("queued batch")
    };
    assert_eq!(batch.phase, QuestionPhase::QuestionReplyQueued as i32);
    assert!(!batch.answerable);
    let rejection = query_host(
        &router,
        &mut device,
        "reanswer-queued-batch",
        RequestPayload {
            payload: Some(request_payload::Payload::AnswerQuestion(AnswerQuestion {
                session_id: session,
                batch_id: batch.batch_id.clone(),
                source_epoch: batch.source_epoch.clone(),
                expected_version: batch.version,
                expected_digest: batch.digest.clone(),
                expected_phase: QuestionPhase::QuestionContinued as i32,
                answers: Vec::new(),
            })),
        },
    )
    .await;
    assert_eq!(rejection.error_code, ErrorCode::Conflict as i32);
    assert_eq!(adapter.answer_count("batch"), 0);
}
#[tokio::test]
async fn a_rejected_capability_recovery_keeps_the_unsupported_code() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-cap",
            "reg-cap",
            "reg-cap",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-cap").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let send = query_host(
        &router,
        &mut device,
        "q-cap-send",
        RequestPayload {
            payload: Some(request_payload::Payload::SendMessage(
                whalerein_proto::SendMessage {
                    session_id: session,
                    text: "unsupported".into(),
                    delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
                    images: Vec::new(),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        send.error_code,
        whalerein_proto::ErrorCode::UnsupportedCapability as i32,
        "the initial rejection is an unsupported capability: {send:?}"
    );

    let recovered = query(
        &router,
        &mut device,
        "q-cap-recover",
        RequestPayload {
            payload: Some(request_payload::Payload::GetCommandResult(
                whalerein_proto::GetCommandResult {
                    command_id: "q-cap-send".into(),
                },
            )),
        },
    )
    .await;
    let Some(response_payload::Payload::CommandResult(result)) = recovered.payload else {
        panic!("command result payload");
    };
    assert!(result.found, "the rejected command result is durable");
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::UnsupportedCapability as i32,
        "recovering the terminal result must preserve the rejection class: {result:?}"
    );
}

#[tokio::test]
async fn history_page_that_cannot_fit_a_message_is_payload_too_large() {
    let (_hub, router, _device) = fixture().await;
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let receipt = crate::OperationReceipt {
        operation_id: "op".into(),
        state: crate::ReceiptState::Confirmed,
        instance: None,
        session: Some(session),
        detail: None,
        result: Some(serde_json::json!({
            "messages": [
                {"message_id": "m1", "role": "user", "text": "a".repeat(2048), "blocks": []},
                {"message_id": "m2", "role": "assistant", "text": "b".repeat(2048), "blocks": []}
            ],
            "next_cursor": null,
            "complete": true
        })),
    };
    let read = whalerein_proto::HistoryRead {
        max_bytes: 64,
        ..Default::default()
    };
    let error = router
        .history_response(&receipt, "device", &read)
        .expect_err("a page that cannot fit one message must not silently drop it");
    assert_eq!(error.0, whalerein_proto::ErrorCode::PayloadTooLarge);
}

#[test]
fn result_object_expires_at_never_outlives_parent_request_deadline() {
    let now = 1_700_000_000_000_i64;
    // Standard 30-second query deadline must NOT be extended to now + 120s,
    // otherwise Access rejects the relay object reservation with 403.
    let short_deadline = now + 30_000;
    assert_eq!(
        super::result_object_expires_at(short_deadline, now),
        short_deadline
    );
    // Longer deadline is preserved verbatim.
    let long_deadline = now + 300_000;
    assert_eq!(
        super::result_object_expires_at(long_deadline, now),
        long_deadline
    );
    // Missing deadline (<= 0) falls back to the default TTL.
    assert_eq!(
        super::result_object_expires_at(0, now),
        now + super::RESULT_OBJECT_FALLBACK_TTL_MS
    );
}

#[tokio::test]
async fn encrypted_requests_reject_missing_body_device_and_proof_context() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;

    // A non-referenced request must carry an encrypted body.
    let empty = router
        .handle(request(
            "enc-empty",
            RequestKind::Query,
            &device,
            Vec::new(),
        ))
        .await
        .unwrap();
    assert_eq!(
        empty.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    // The scope check allows an empty device id, but the encrypted lane needs
    // a real Device identity.
    let mut no_device = request("enc-no-device", RequestKind::Query, &device, vec![1, 2, 3]);
    no_device.device_id.clear();
    let rejected = router.handle(no_device).await.unwrap();
    assert_eq!(
        rejected.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    // A managed session that expects a proof needs a staged authority.
    let mut proof = request(
        "enc-proof-empty",
        RequestKind::Query,
        &device,
        vec![1, 2, 3],
    );
    proof.proof_expected = true;
    let denied = router.handle(proof).await.unwrap();
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    let mut unknown = request(
        "enc-proof-unknown",
        RequestKind::Query,
        &device,
        vec![1, 2, 3],
    );
    unknown.proof_expected = true;
    unknown.device_session_id = "missing-session".into();
    let denied = router.handle(unknown).await.unwrap();
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn session_proofs_require_an_unexpired_matching_authority() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let now = crate::util::now_unix_ms();

    let mut expired = request("proof-expired", RequestKind::Query, &device, vec![1, 2, 3]);
    expired.proof_expected = true;
    expired.device_session_id = "expired-session".into();
    router.session_authorities.lock().unwrap().insert(
        "expired-session".into(),
        scoped_authority("expired-session", PHONE, now - 1),
    );
    let denied = router.handle(expired).await.unwrap();
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    let mut unrouted = request("proof-no-route", RequestKind::Query, &device, vec![1, 2, 3]);
    unrouted.proof_expected = true;
    unrouted.device_session_id = "live-session".into();
    router.session_authorities.lock().unwrap().insert(
        "live-session".into(),
        scoped_authority("live-session", PHONE, now + 60_000),
    );
    let denied = router.handle(unrouted).await.unwrap();
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );

    // A route exists, but the staged authority was issued for another
    // workspace/issuer/audience, so it can never authorize this session.
    router.set_cloud_route(super::CloudRoute {
        service: "service".into(),
        environment: "production".into(),
        node_id: "node".into(),
        incarnation: "1".into(),
        generation: 1,
        workspace_id: "ws".into(),
        issuer: "https://cloud.example".into(),
        audience: "https://access.example".into(),
    });
    let mut mismatched = request("proof-scope", RequestKind::Query, &device, vec![1, 2, 3]);
    mismatched.proof_expected = true;
    mismatched.device_session_id = "live-session".into();
    let denied = router.handle(mismatched).await.unwrap();
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn malformed_and_replayed_encrypted_frames_are_rejected() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;

    let malformed = router
        .handle(request(
            "enc-malformed",
            RequestKind::Query,
            &device,
            vec![9, 9, 9],
        ))
        .await
        .unwrap();
    assert_eq!(
        malformed.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );

    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad(&device, "enc-replay", expires);
    let frame = device.seal(
        &aad,
        &RequestPayload {
            payload: Some(request_payload::Payload::Ping(Ping {
                client_time_unix_ms: 1,
            })),
        },
    );
    let body = frame.encode_to_vec();
    let mut first = request("enc-replay", RequestKind::Query, &device, body.clone());
    first.expires_at_unix_ms = expires;
    let result = router.handle(first).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    let mut replay = request("enc-replay", RequestKind::Query, &device, body);
    replay.expires_at_unix_ms = expires;
    let result = router.handle(replay).await.unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    assert_eq!(result.error_message, "duplicate or stale frame");
}

#[tokio::test]
async fn runtime_snapshot_projects_sources_channels_and_connected_clients() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let response = query(
        &router,
        &mut device,
        "q-runtime-snapshot",
        RequestPayload {
            payload: Some(request_payload::Payload::GetRuntimeSnapshot(
                Default::default(),
            )),
        },
    )
    .await;
    let response_payload::Payload::RuntimeSnapshot(view) = response.payload.unwrap() else {
        panic!("runtime snapshot response expected");
    };
    let snapshot = crate::runtime::RuntimeSnapshot::from_json(&view.snapshot).unwrap();
    assert_eq!(snapshot.connected_clients, 1);
    assert!(snapshot.started_at_unix_ms > 0);
    assert!(snapshot
        .sources
        .iter()
        .any(|source| source.product == "synthetic"));
    // Channel ids are Host-local and projected anonymously on the wire.
    assert!(snapshot
        .channels
        .iter()
        .all(|channel| channel.id.starts_with("channel-")));
    assert!(snapshot
        .watches
        .iter()
        .all(|watch| watch.id.starts_with("watch-")));
}

#[tokio::test]
async fn cloud_disconnect_history_records_urgent_and_stable_windows() {
    let (_hub, router, _device) = fixture().await;
    // The very first loss happens while the link is still connecting, so it
    // records history without degrading a link that was never ready.
    router.note_cloud_lost();
    assert_eq!(router.recent_disconnect_count(), 1);

    router.note_cloud_ready();
    router.note_cloud_lost();
    assert_eq!(router.recent_disconnect_count(), 2);

    let notifier = router.disconnect_notifier();
    let waiter = tokio::spawn(async move { notifier.notified().await });
    tokio::task::yield_now().await;
    router.note_cloud_lost();
    tokio::time::timeout(Duration::from_secs(2), waiter)
        .await
        .expect("three rapid disconnects wake the urgent route check")
        .unwrap();

    // A link that stays ready for a minute clears the stale history so a
    // sleep/wake cycle never triggers a later urgent migration.
    router.note_cloud_ready();
    *router
        .ready_since
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner()) =
        Some(std::time::Instant::now() - Duration::from_secs(61));
    assert_eq!(router.recent_disconnect_count(), 0);
    assert_eq!(router.connected_client_count(), 0);
}

#[tokio::test]
async fn urgent_disconnect_wakeup_is_retained_while_the_route_check_is_busy() {
    let (_hub, router, _device) = fixture().await;
    router.note_cloud_ready();
    router.note_cloud_lost();
    router.note_cloud_lost();
    let notifier = router.disconnect_notifier();
    // The idle monitor is inside a route check and not awaiting the notifier
    // when the third disconnect in the window crosses the urgent threshold.
    // That wakeup must be remembered so the next wait does not sleep for the
    // full check interval.
    router.note_cloud_lost();
    tokio::time::timeout(Duration::from_millis(250), notifier.notified())
        .await
        .expect("the urgent disconnect wakeup must be retained when no waiter is registered");
}

#[tokio::test]
async fn a_rejected_publish_ack_is_recorded_as_a_transport_diagnostic() {
    use crate::observe::Diagnostics;

    let (_hub, router, _device) = fixture().await;
    let diagnostics = Arc::new(Diagnostics::new());
    router.set_diagnostics(Arc::clone(&diagnostics));

    assert!(
        !crate::transport::ws::note_publish_rejected(&router, 0),
        "a success ACK is not a rejection"
    );
    assert_eq!(diagnostics.len(), 0);

    assert!(crate::transport::ws::note_publish_rejected(&router, 1));
    let recent = diagnostics.recent();
    assert_eq!(
        recent.len(),
        1,
        "the rejection must be visible, not only logged"
    );
    assert_eq!(recent[0].code, "transport_publish_rejected");
}

#[tokio::test]
async fn history_read_size_failure_is_payload_too_large() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_read_history_error(|| crate::AdapterError::ResponseTooLarge)
        .with_session(crate::synthetic::session(
            "native-1", "One", true, true, None,
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate("reg-a").unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-history-size-list",
        RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: Some(instance.public_id.clone()),
                ..Default::default()
            })),
        },
    )
    .await;
    let response_payload::Payload::SessionList(sessions) = sessions.payload.unwrap() else {
        panic!("sessions");
    };
    let session = sessions.sessions[0].session_id.clone();
    // A single complete message that cannot be fetched in a page must keep the
    // explicit payload_too_large class. Reporting an uncertain/unavailable
    // source failure tells the client to retry a read that cannot progress.
    let page = query_host(
        &router,
        &mut device,
        "q-history-size",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: session.clone(),
                    max_messages: 10,
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        page.error_code,
        whalerein_proto::ErrorCode::PayloadTooLarge as i32,
        "an adapter response-size failure must stay payload_too_large: {page:?}"
    );
    assert_eq!(page.error_message, "payload_too_large");
    let exact = query_host(
        &router,
        &mut device,
        "q-history-size-exact",
        RequestPayload {
            payload: Some(request_payload::Payload::ReadHistory(
                whalerein_proto::HistoryRead {
                    session_id: session,
                    max_messages: 10,
                    exact: Some(whalerein_proto::CommittedMessageRef {
                        message_id: "m1".into(),
                        ..Default::default()
                    }),
                    ..Default::default()
                },
            )),
        },
    )
    .await;
    assert_eq!(
        exact.error_code,
        whalerein_proto::ErrorCode::PayloadTooLarge as i32,
        "an exact read size failure must keep payload_too_large: {exact:?}"
    );
}

#[tokio::test]
async fn a_dropped_router_stops_its_background_loops() {
    let (hub, router, _device) = fixture().await;
    let shutdown = router.shutdown_sender();
    // Let the three spawned loops (attachment maintenance, catalog broadcaster,
    // catalog reconciler) enter their wait points.
    for _ in 0..8 {
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shutdown.receiver_count(),
        3,
        "all three background loops should hold a shutdown receiver while the router lives"
    );

    // The Hub outlives a transport rebuild; dropping the replaced router must
    // cooperatively stop all three loops instead of leaving them running.
    drop(router);
    for _ in 0..32 {
        if shutdown.receiver_count() == 0 {
            break;
        }
        tokio::task::yield_now().await;
    }
    assert_eq!(
        shutdown.receiver_count(),
        0,
        "a dropped router must stop all three background loops"
    );
    drop(hub);
}
