//! In-process transport tests: a device performs the Noise handshake and
//! exchanges encrypted frames with the Host router.

use super::{history_blocks, source_capabilities};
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
    request_payload, response_payload, ChannelHello, EncryptedFrame, HostRequest, HostResult,
    ListSessions, Ping, RequestKind, RequestPayload, ResponsePayload,
};

use super::{HostRouter, APPLICATION_PROTOCOL, RELAY_VERSION, ROUTING_VERSION};
use crate::synthetic::SyntheticAdapter;
use crate::transport::crypto::{
    channel_prologue, request_aad, ChannelKeys, HostIdentity, RequestAad,
};
use crate::{AuthorityId, DeviceId, Hub, HubConfig, Rights, ServiceMode};

const PHONE: &str = "phone";

fn take_envelope(outbound: super::Outbound) -> whalerein_proto::EventEnvelope {
    match outbound {
        super::Outbound::Event { envelope, .. } | super::Outbound::Live { envelope, .. } => {
            envelope
        }
    }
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
    let (outbox, _receiver) = tokio::sync::mpsc::unbounded_channel();
    router.set_outbox(outbox);
    // Keep the temp dir alive for the duration of the test.
    std::mem::forget(dir);
    (hub, router, device)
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

fn aad(device: &Device, id: &str, expires: i64) -> Vec<u8> {
    request_aad(&RequestAad {
        request_id: id,
        host_id: "host-1",
        device_id: &device.id,
        kind: RequestKind::Query,
        command_id: "",
        expires_at_unix_ms: expires,
    })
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

async fn attach_shared(hub: &Hub, registration: &str) {
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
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
        )),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    let candidate = adapter.candidate(registration).unwrap();
    let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
}

async fn query_host(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    payload: RequestPayload,
) -> HostResult {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad(device, id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(id, RequestKind::Query, device, frame.encode_to_vec());
    request.expires_at_unix_ms = expires;
    router.handle(request).await.unwrap()
}

async fn query(
    router: &HostRouter,
    device: &mut Device,
    id: &str,
    payload: RequestPayload,
) -> ResponsePayload {
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad(device, id, expires);
    let frame = device.seal(&aad, &payload);
    let mut request = request(id, RequestKind::Query, device, frame.encode_to_vec());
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
    claim.noise_message = message[..len].to_vec();
    claim.device_auth_hash = auth_hash.clone();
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
    let (claim, result) =
        exchange_standalone(router, device, claim_id, &format!("hash-{claim_id}")).await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let pending = PairingClaimResult::decode(result.result_body.as_slice()).unwrap();
    assert_eq!(pending.status(), PairingClaimStatus::PendingApproval);
    assert!(!pending.authorized);
    assert!(pending.grant_id.is_empty());
    assert_eq!(
        router.owner_snapshot(Default::default()).pairing_requests[0].display_name,
        "Phone"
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
    router.decide_pairing(claim_id, true).unwrap();
    let authorize = PairingClaim {
        phase: PairingPhase::Authorize as i32,
        noise_message: Vec::new(),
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
    reply.grant_id
}

#[tokio::test]
async fn standalone_approval_resumes_the_same_grant_after_host_restart() {
    use whalerein_proto::{PairingClaimResult, PairingClaimStatus, PairingPhase};

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let identity = HostIdentity::generate();
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "resume-claim").await;
    let id = DeviceId::parse(device.id.clone()).unwrap();
    assert!(hub.transport_peer(&id).unwrap().is_none());
    claim.phase = PairingPhase::Status as i32;
    let call = |claim: &whalerein_proto::PairingClaim| {
        request(
            "resume-status",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        )
    };
    let mut changed = claim.clone();
    changed.device_auth_hash = vec![2u8; 32];
    let wrong = router.handle(call(&changed)).await.unwrap();
    assert_eq!(
        wrong.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
    let result = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        PairingClaimResult::decode(&*result.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::PendingApproval
    );
    router.decide_pairing(&claim.claim_id, true).unwrap();
    assert!(hub.transport_peer(&id).unwrap().is_none());
    drop(router);
    drop(hub);

    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    let result = router.handle(call(&claim)).await.unwrap();
    let pending = PairingClaimResult::decode(&*result.result_body).unwrap();
    assert_eq!(pending.status(), PairingClaimStatus::ApprovedPendingCommit);
    assert!(!pending.grant_id.is_empty());
    let original_status = claim.clone();
    claim.phase = PairingPhase::Commit as i32;
    let missing_generation = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        missing_generation.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    assert!(hub.transport_peer(&id).unwrap().is_none());
    claim.noise_message.clear();
    claim.grant_generation = 1;
    claim.phase = PairingPhase::Commit as i32;
    for _ in 0..2 {
        let result = router.handle(call(&claim)).await.unwrap();
        let committed = PairingClaimResult::decode(&*result.result_body).unwrap();
        assert_eq!(committed.status(), PairingClaimStatus::Committed);
        assert_eq!(committed.grant_id, pending.grant_id);
    }
    assert_eq!(
        hub.transport_peer(&id).unwrap().unwrap().1,
        pending.grant_id
    );
    assert_eq!(
        router.owner_snapshot(Default::default()).paired_devices[0].display_name,
        "Phone"
    );
    claim.grant_generation = 2;
    let changed = router.handle(call(&claim)).await.unwrap();
    assert_eq!(
        changed.error_code,
        whalerein_proto::ErrorCode::InvalidArgument as i32
    );
    router.revoke_device(&device.id).unwrap();
    assert!(hub.transport_peer(&id).unwrap().is_none());
    assert!(router.owner_snapshot(Default::default()).paired_devices[0].revoked);
    let revoked_status = router.handle(call(&original_status)).await.unwrap();
    assert_eq!(
        revoked_status.error_code,
        whalerein_proto::ErrorCode::PairingCommittedUnavailable as i32
    );
}

#[tokio::test]
async fn standalone_rejected_pairing_cannot_commit_or_open_a_channel() {
    use whalerein_proto::{PairingClaimResult, PairingClaimStatus, PairingPhase};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "reject-claim").await;
    router.decide_pairing(&claim.claim_id, false).unwrap();
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    claim.phase = PairingPhase::Status as i32;
    let response = router
        .handle(request(
            "denied-status",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        PairingClaimResult::decode(&*response.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::Rejected
    );
    claim.phase = PairingPhase::Authorize as i32;
    let response = router
        .handle(request(
            "denied-auth",
            RequestKind::PairingAuthorize,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        response.error_code,
        whalerein_proto::ErrorCode::ApprovalRejected as i32
    );
    assert!(hub
        .transport_peer(&DeviceId::parse(device.id).unwrap())
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn owner_revocation_retry_keeps_the_exact_old_grant_after_host_restart() {
    use base64::{engine::general_purpose::STANDARD, Engine as _};
    use ed25519_dalek::{Signature, Verifier, VerifyingKey};

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let origin = format!("http://{}", listener.local_addr().unwrap());
    let recorder = tokio::spawn(async move {
        let mut results = Vec::new();
        for status in ["503 Service Unavailable", "204 No Content"] {
            let (mut connection, _) = listener.accept().await.unwrap();
            results.push(read_http_request(&mut connection).await.unwrap());
            let response =
                format!("HTTP/1.1 {status}\r\nContent-Length: 0\r\nConnection: close\r\n\r\n");
            connection.write_all(response.as_bytes()).await.unwrap();
        }
        results
    });
    let state = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let identity = HostIdentity::generate();
    let access = crate::transport::access::AccessClient::new(origin);
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    router.set_access(access.clone());
    let mut device = Device::new();
    let first = pair_standalone(&router, &mut device, "original-claim", 1).await;
    device.grant_generation = 1;
    establish(&router, &mut device).await;
    assert_eq!(router.owner_snapshot(Default::default()).clients.len(), 1);

    let (_, duplicate) =
        exchange_standalone(&router, &mut device, "already-paired", "different-hash").await;
    assert_eq!(
        duplicate.error_code,
        whalerein_proto::ErrorCode::PairingFenced as i32
    );
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    assert_eq!(
        hub.transport_peer(&DeviceId::parse(&device.id).unwrap())
            .unwrap()
            .unwrap()
            .1,
        first
    );

    router.revoke_device(&device.id).unwrap();
    assert!(router.owner_snapshot(Default::default()).clients.is_empty());
    let refused = try_handshake(&router, &mut device, "reconnect-with-revoked-grant").await;
    assert_eq!(
        refused.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    router.flush_owner_revocations().await;
    assert_eq!(
        hub.store()
            .owner_revocations(authority.as_str())
            .unwrap()
            .len(),
        1
    );
    drop(router);
    drop(hub);

    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    router.set_access(access);
    let second = pair_standalone(&router, &mut device, "renewed-claim", 2).await;
    assert_ne!(first, second);
    router.flush_owner_revocations().await;
    assert!(hub
        .store()
        .owner_revocations(authority.as_str())
        .unwrap()
        .is_empty());
    let current = hub
        .transport_peer(&DeviceId::parse(&device.id).unwrap())
        .unwrap()
        .unwrap();
    assert_eq!(current.1, second);
    let requests = tokio::time::timeout(Duration::from_secs(3), recorder)
        .await
        .unwrap()
        .unwrap();
    let key = VerifyingKey::from_bytes(&router.identity.authorization_public_key()).unwrap();
    for wire in requests {
        assert!(wire.starts_with(b"POST /v1/hosts/host-1/devices/phone/revocation "));
        let value: serde_json::Value = serde_json::from_slice(request_body_bytes(&wire)).unwrap();
        assert_eq!(value["grantId"], first);
        assert_eq!(value["grantGeneration"], "1");
        let timestamp = value["signedAtUnixMs"].as_str().unwrap();
        let signature = STANDARD
            .decode(value["signature"].as_str().unwrap())
            .unwrap();
        let signature = Signature::from_slice(&signature).unwrap();
        let message = format!("whalerein/v1/host-auth|revoke|host-1|phone|{first}|1|{timestamp}");
        key.verify(message.as_bytes(), &signature).unwrap();
    }
}

#[tokio::test]
async fn expired_standalone_request_cannot_be_approved_or_polled_as_pending() {
    use whalerein_proto::PairingPhase;
    let state = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(state.path())).unwrap();
    let authority = AuthorityId::standalone("fixture").unwrap();
    hub.set_authority(authority.clone(), ServiceMode::Standalone)
        .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let mut device = Device::new();
    let mut claim = finish_standalone(&router, &mut device, "expired-claim").await;
    claim.phase = PairingPhase::Status as i32;
    let expired = router
        .standalone_pairing(
            &request(
                "expired-status",
                RequestKind::PairingClaim,
                &device,
                claim.encode_to_vec(),
            ),
            &claim,
            PairingPhase::Status,
            claim.expires_at_unix_ms,
        )
        .unwrap();
    let response = whalerein_proto::PairingClaimResult::decode(&*expired.result_body).unwrap();
    assert_eq!(
        response.status(),
        whalerein_proto::PairingClaimStatus::Expired
    );
    assert!(response.grant_id.is_empty());
    hub.store()
        .prune_standalone_claims(authority.as_str(), claim.expires_at_unix_ms)
        .unwrap();
    assert!(router
        .owner_snapshot(Default::default())
        .pairing_requests
        .is_empty());
    assert!(router.decide_pairing(&claim.claim_id, true).is_err());
    claim.phase = PairingPhase::Status as i32;
    let result = router
        .handle(request(
            "expired-poll",
            RequestKind::PairingClaim,
            &device,
            claim.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Expired as i32
    );
}

#[tokio::test]
async fn a_standalone_invitation_binds_only_one_proved_claim() {
    use whalerein_proto::{ErrorCode, PairingClaimResult, PairingClaimStatus};
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path())).unwrap();
    hub.set_authority(
        AuthorityId::standalone("fixture").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub, "host-1", HostIdentity::generate());
    let mut first = Device::new();
    finish_standalone(&router, &mut first, "original").await;
    let mut other = Device::new();
    other.id = "another-device".into();
    let (_, rejected) = exchange_standalone(&router, &mut other, "replay", "hash-original").await;
    assert_eq!(rejected.error_code, ErrorCode::PairingFenced as i32);
    let pending = router.owner_snapshot(Default::default());
    assert_eq!(pending.pairing_requests.len(), 1);
    assert_eq!(pending.pairing_requests[0].claim_id, "original");
    assert!(pending.paired_devices.is_empty());

    let db = rusqlite::Connection::open(router.hub.store().path()).unwrap();
    db.execute_batch(
        "CREATE TRIGGER reject_owner_storage BEFORE INSERT ON standalone_claims
         BEGIN SELECT RAISE(ABORT, 'fixture storage failure'); END;",
    )
    .unwrap();
    let (_, failed) =
        exchange_standalone(&router, &mut other, "storage-failed", "another-hash").await;
    assert_eq!(failed.error_code, ErrorCode::Internal as i32);
    db.execute_batch("DROP TRIGGER reject_owner_storage;")
        .unwrap();
    let (_, retry) = exchange_standalone(&router, &mut other, "new-claim", "another-hash").await;
    assert_eq!(
        PairingClaimResult::decode(&*retry.result_body)
            .unwrap()
            .status(),
        PairingClaimStatus::PendingApproval,
    );
    assert_eq!(
        router
            .owner_snapshot(Default::default())
            .pairing_requests
            .len(),
        2
    );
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

#[tokio::test]
async fn a_revocation_notice_drops_the_channel_and_acks() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let notice = whalerein_proto::RevocationNotice {
        replay_id: "replay-1".into(),
        device_ids: vec![PHONE.into()],
        r#final: true,
        revoked_at_unix_ms: 1,
        grant_generations: Default::default(),
    };
    let result = router
        .handle(request(
            "rev-1",
            RequestKind::Revocation,
            &device,
            notice.encode_to_vec(),
        ))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    let ack = whalerein_proto::RevocationAck::decode(result.result_body.as_slice()).unwrap();
    assert_eq!(ack.replay_id, "replay-1");
    assert_eq!(router.channel_count(), 0);
    assert!(
        router
            .handle(request(
                "rev-bad",
                RequestKind::Revocation,
                &device,
                vec![9, 9, 9]
            ))
            .await
            .unwrap()
            .error_code
            == whalerein_proto::ErrorCode::InvalidArgument as i32
    );
}

#[tokio::test]
async fn a_revoked_device_cannot_rehandshake_or_rewatch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let _watch = open_watch(&router, &mut device, "q-rev-watch", &session).await;

    let result = apply_revocation(
        &router,
        &device,
        "replay-final",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{result:?}"
    );
    assert!(!router.revocations_pending());
    assert_eq!(router.channel_count(), 0);
    assert!(router.active_watch_ids().is_empty());
    assert!(
        hub.transport_peer(&DeviceId::parse(PHONE).unwrap())
            .unwrap()
            .is_none(),
        "the active grant and its transport key are revoked"
    );
    assert!(matches!(
        hub.catalog(&DeviceId::parse(PHONE).unwrap()),
        Err(crate::HubError::Revoked)
    ));

    // A revoked Device cannot open a replacement channel.
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let result = router
        .handle(request("h-revoked", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );

    // Nor can it revive a watch over the old channel.
    let result = query_host(
        &router,
        &mut device,
        "q-revoked-watch",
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
async fn a_revoked_standalone_device_can_pair_again_with_a_fresh_grant() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, _receiver) = tokio::sync::mpsc::unbounded_channel();
    router.set_outbox(outbox);
    let mut device = Device::new();
    attach_shared(&hub, "reg-a").await;

    // First Standalone pairing: Access commits generation one.
    let first = pair_standalone(&router, &mut device, "claim-1", 1).await;
    device.grant_generation = 1;
    device.keys = None;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first_watch = open_watch(&router, &mut device, "q-watch-1", &session).await;
    assert!(!first_watch.is_empty());

    // Revoking that generation drops its channel and watch.
    let revoked = apply_revocation(
        &router,
        &device,
        "revoke-gen-1",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        revoked.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{revoked:?}"
    );
    assert!(router.active_watch_ids().is_empty());
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_none());

    // The revoked generation stays fenced.
    let denied = try_handshake(&router, &mut device, "h-revoked-gen-1").await;
    assert_eq!(
        denied.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );

    // Re-pairing commits a newer generation, which supersedes the old fence.
    let second = pair_standalone(&router, &mut device, "claim-2", 2).await;
    assert_ne!(first, second);
    device.grant_generation = 2;
    device.keys = None;
    establish(&router, &mut device).await;
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_some());
    let session = only_session(&router, &mut device).await;
    let second_watch = open_watch(&router, &mut device, "q-watch-2", &session).await;
    assert!(!second_watch.is_empty());

    // Revoking the new generation fences it again.
    let revoked = apply_revocation(
        &router,
        &device,
        "revoke-gen-2",
        &[PHONE],
        true,
        &[(PHONE, 2)],
    )
    .await;
    assert_eq!(
        revoked.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{revoked:?}"
    );
    assert!(router.active_watch_ids().is_empty());
    let denied = try_handshake(&router, &mut device, "h-revoked-gen-2").await;
    assert_eq!(
        denied.status,
        whalerein_proto::OnlineStatus::Rejected as i32
    );
    assert_eq!(
        denied.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
    let watch = query_host(
        &router,
        &mut device,
        "q-revoked-watch-gen-2",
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
    assert_eq!(watch.status, whalerein_proto::OnlineStatus::Rejected as i32);
    assert_eq!(
        watch.error_code,
        whalerein_proto::ErrorCode::Forbidden as i32
    );
}

#[tokio::test]
async fn a_stale_revocation_preserves_the_repaired_generation() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::parse("standalone:local").unwrap(),
        ServiceMode::Standalone,
    )
    .unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", HostIdentity::generate());
    let (outbox, _receiver) = tokio::sync::mpsc::unbounded_channel();
    router.set_outbox(outbox);
    let mut device = Device::new();
    attach_shared(&hub, "reg-a").await;
    let authority = hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // Re-pairing commits generation 2 and installs a channel under it.
    pair_standalone(&router, &mut device, "claim-repaired", 2).await;
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2),
        "pairing COMMIT persists the generation it activated"
    );
    device.grant_generation = 2;
    device.keys = None;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-stale-watch", &session).await;
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2)
    );

    // A delayed replay for the replaced generation 1 is acknowledged, but it
    // must not revoke the repaired grant or drop its peer/channel/watch.
    let stale = apply_revocation(
        &router,
        &device,
        "replay-stale-1",
        &[PHONE],
        true,
        &[(PHONE, 1)],
    )
    .await;
    assert_eq!(
        stale.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{stale:?}"
    );
    let ack = whalerein_proto::RevocationAck::decode(stale.result_body.as_slice()).unwrap();
    assert_eq!(ack.replay_id, "replay-stale-1");
    assert!(!router.revocations_pending());
    assert!(
        hub.transport_peer(&DeviceId::parse(PHONE).unwrap())
            .unwrap()
            .is_some(),
        "the repaired Noise key survives a stale notice"
    );
    assert!(
        hub.store()
            .active_grant_for_device(&authority, PHONE)
            .expect("active grant")
            .is_some(),
        "the repaired grant survives a stale notice"
    );
    assert_eq!(
        hub.store()
            .installed_generation(&authority, PHONE)
            .expect("installed generation"),
        Some(2),
        "the stale notice cannot roll the installed generation back"
    );
    assert_eq!(
        hub.store()
            .revocation_generation(&authority, PHONE)
            .expect("revocation watermark"),
        Some(1),
        "the stale notice is still recorded as applied"
    );
    assert!(router.has_channel("channel-1"));
    assert_eq!(router.active_watch_ids(), vec![watch_id.clone()]);
    // The still-live channel keeps serving the repaired device.
    let check = query_host(
        &router,
        &mut device,
        "q-stale-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        check.error_code, 0,
        "the channel and watch must remain usable: {check:?}"
    );

    // The matching generation still revokes everything.
    let current = apply_revocation(
        &router,
        &device,
        "replay-current-2",
        &[PHONE],
        true,
        &[(PHONE, 2)],
    )
    .await;
    assert_eq!(
        current.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{current:?}"
    );
    assert_eq!(router.channel_count(), 0);
    assert!(router.active_watch_ids().is_empty());
    assert!(hub
        .transport_peer(&DeviceId::parse(PHONE).unwrap())
        .unwrap()
        .is_none());
}

#[test]
fn a_final_replay_cannot_open_the_gate_while_an_earlier_notice_applies() {
    let gate = super::RevocationGate::default();
    let earlier = gate.enter();
    let final_ticket = gate.enter();

    // The final notice wins the apply lock while the earlier notice is still
    // in flight. Its success must not open the gate yet.
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, final_ticket, true, true);
    }
    assert!(
        !gate.leave(),
        "the final notice cannot open the gate while an earlier notice applies"
    );

    // Once the earlier notice also succeeds, the last notice may open it.
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, earlier, false, true);
    }
    assert!(
        gate.leave(),
        "the gate opens only after the last in-flight notice succeeds"
    );

    // A failed earlier notice keeps the gate closed for an authoritative
    // replay even after the final notice succeeded.
    let gate = super::RevocationGate::default();
    let earlier = gate.enter();
    let final_ticket = gate.enter();
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, final_ticket, true, true);
    }
    assert!(!gate.leave());
    {
        let mut batch = gate.lock();
        gate.record(&mut batch, earlier, false, false);
    }
    assert!(
        !gate.leave(),
        "a failed notice in the batch keeps the gate closed"
    );
}

#[tokio::test]
async fn expired_session_authorities_are_reaped() {
    let (_hub, router, device) = fixture().await;
    let now = crate::util::now_unix_ms();
    {
        let mut authorities = router
            .session_authorities
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        authorities.insert(
            "expired-session".into(),
            scoped_authority("expired-session", PHONE, now - 1),
        );
        authorities.insert(
            "live-session".into(),
            scoped_authority("live-session", PHONE, now + 60_000),
        );
    }

    router.prune_expired();
    assert_eq!(
        router.session_authority_count(),
        1,
        "the expired authority is reaped and the live one is retained"
    );

    // A replacement broker connection discards staged authorities.
    router.reset_connection();
    assert_eq!(router.session_authority_count(), 0);

    // Ending the Device session (revocation) also drops its staged authority.
    router
        .session_authorities
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .insert(
            "device-session".into(),
            scoped_authority("device-session", PHONE, now + 60_000),
        );
    apply_revocation(&router, &device, "replay-end-session", &[PHONE], true, &[]).await;
    assert_eq!(router.session_authority_count(), 0);
}

#[tokio::test]
async fn a_reconnect_waits_for_the_final_revocation_replay() {
    let (_hub, router, mut device) = fixture().await;
    router.reset_connection();
    assert!(
        router.revocations_pending(),
        "a broker connect fences new channels"
    );

    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let gated = router
        .handle(request("h-gate-1", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(gated.status, whalerein_proto::OnlineStatus::Rejected as i32);
    assert_eq!(
        gated.error_code,
        whalerein_proto::ErrorCode::RevocationsPending as i32
    );

    // A non-final replay applies its devices but leaves the gate closed.
    let partial = apply_revocation(&router, &device, "replay-partial", &[], false, &[]).await;
    assert_eq!(
        partial.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    assert!(router.revocations_pending());

    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let still_gated = router
        .handle(request("h-gate-2", RequestKind::Handshake, &device, hello))
        .await
        .unwrap();
    assert_eq!(
        still_gated.error_code,
        whalerein_proto::ErrorCode::RevocationsPending as i32
    );

    // Only the final authoritative replay opens the gate.
    replay_final_revocation(&router, &device).await;
    establish(&router, &mut device).await;
    assert_eq!(router.channel_count(), 1);
}

#[tokio::test]
async fn list_sessions_requires_a_selection_with_two_instances() {
    let (hub, router, mut device) = fixture().await;
    let adapter = std::sync::Arc::new(crate::synthetic::SyntheticAdapter::new(vec![
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-a",
            "reg-a",
            "reg-a",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session("a", "A", true, true, None)),
        crate::synthetic::SyntheticInstanceSpec::new(
            "reg-b",
            "reg-b",
            "reg-b",
            crate::StoreKind::Isolated,
        )
        .with_session(crate::synthetic::session("b", "B", true, true, None)),
    ]));
    let _ = hub.register_adapter(adapter.clone());
    for registration in ["reg-a", "reg-b"] {
        let candidate = adapter.candidate(registration).unwrap();
        let instance = hub.attach_candidate("synthetic", &candidate).await.unwrap();
        hub.set_checked(&instance.public_id, true).unwrap();
        hub.refresh_inventory(&instance.public_id).await.unwrap();
    }
    establish(&router, &mut device).await;
    let expires = crate::util::now_unix_ms() + 30_000;
    let aad = aad(&device, "q-many", expires);
    let frame = device.seal(
        &aad,
        &RequestPayload {
            payload: Some(request_payload::Payload::ListSessions(ListSessions {
                instance_id: None,
                ..Default::default()
            })),
        },
    );
    let mut raw = request("q-many", RequestKind::Query, &device, frame.encode_to_vec());
    raw.expires_at_unix_ms = expires;
    let result = router.handle(raw).await.unwrap();
    assert_eq!(result.status, whalerein_proto::OnlineStatus::Failed as i32);
    assert_eq!(
        result.error_code,
        whalerein_proto::ErrorCode::SelectionRequired as i32
    );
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
async fn model_catalog_selects_the_named_agent() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    let agent_id = hub.owner_catalog().unwrap()[0].public_id.clone();
    establish(&router, &mut device).await;
    let models = query_host(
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
    assert_eq!(
        models.status,
        whalerein_proto::OnlineStatus::Succeeded as i32,
        "{models:?}"
    );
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
    for (id, payload) in [
        (
            "q-interrupt",
            request_payload::Payload::Interrupt(whalerein_proto::Interrupt {
                session_id: session.clone(),
            }),
        ),
        (
            "q-model",
            request_payload::Payload::SelectSessionModel(whalerein_proto::SelectSessionModel {
                session_id: session.clone(),
                provider: "p".into(),
                model: "m".into(),
                effort: Some("high".into()),
                instance_id: Some(instance.clone()),
            }),
        ),
    ] {
        let response = query(
            &router,
            &mut device,
            id,
            RequestPayload {
                payload: Some(payload),
            },
        )
        .await;
        assert!(
            matches!(
                response.payload,
                Some(response_payload::Payload::CommandAccepted(_))
            ),
            "{id}: {response:?}"
        );
    }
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
        noise_message: message[..len].to_vec(),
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
        noise_message: Vec::new(),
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

    // The freshly paired device can complete a channel handshake.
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
        noise_message: vec![1],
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
        noise_message: vec![1],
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
        noise_message: vec![1],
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
        noise_message: vec![7; 16],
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
        noise_message: message[..len].to_vec(),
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
        noise_message: message[..len].to_vec(),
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
        .unwrap();
    let finish = PairingClaim {
        claim_id: "claim-d".into(),
        token_hash: "abcd".into(),
        phase: PairingPhase::Finish as i32,
        noise_message: vec![1, 2, 3],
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
        noise_message: message[..len].to_vec(),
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
    assert_eq!(committed.projection_id, "whalerein/synthetic/v1");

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
    let batch = page.batch.expect("batch");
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
            noise_message: Vec::new(),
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
        noise_message: message[..len].to_vec(),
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
        noise_message: message[..len].to_vec(),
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
        .unwrap();
    let len = device
        .handshake
        .write_message(b"not a pairing finish", &mut message)
        .unwrap();
    let claim = PairingClaim {
        phase: PairingPhase::Finish as i32,
        noise_message: message[..len].to_vec(),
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
        noise_message: message[..len].to_vec(),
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
        .read_message(&reply.noise_message, &mut payload)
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
        noise_message: message[..len].to_vec(),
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
                message_id: "m1".into(),
                role: "user".into(),
                text: "hello".into(),
                blocks: Vec::new(),
            },
            crate::HistoryMessage {
                message_id: "m2".into(),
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
async fn watch_returns_a_baseline_and_unwatch_clears_it() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-w-list",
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
        "q-watch",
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
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    assert!(!ready.watch_id.is_empty());
    let state = ready.state.unwrap();
    assert_eq!(state.session.as_ref().unwrap().session_id, session);
    assert!(!state.live_epoch.is_empty());
    assert_eq!(state.projection_id, "whalerein/hub/v1");

    let unwatch = query(
        &router,
        &mut device,
        "q-unwatch",
        RequestPayload {
            payload: Some(request_payload::Payload::UnwatchSession(
                whalerein_proto::UnwatchSession {
                    watch_id: ready.watch_id,
                },
            )),
        },
    )
    .await;
    assert!(unwatch.payload.is_none());
    assert!(
        router.active_watch_ids().is_empty(),
        "an explicit unwatch releases its watch"
    );
}

#[tokio::test]
async fn a_channel_close_releases_its_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-cc-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id.clone()]);

    // A fresh process may connect on a new channel while the old channel owns
    // a live watch. Closing that old channel is the only path that releases
    // the watch; the sibling handshake must not supersede it.
    reconnect(&router, &mut device, "channel-2").await;
    assert_eq!(
        router.active_watch_ids(),
        vec![watch_id.clone()],
        "a sibling channel must not close a live watch"
    );
    router.close_channel_for_test("channel-1");
    assert!(
        router.active_watch_ids().is_empty(),
        "closing the owning channel must release its watch"
    );
    let check = query_host(
        &router,
        &mut device,
        "q-cc-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session.clone(),
                },
            )),
        },
    )
    .await;
    assert_eq!(
        check.error_code,
        whalerein_proto::ErrorCode::NotFound as i32,
        "the closed channel must not advertise a dead watch"
    );

    // No Hub restart: the reconnected channel can open a replacement watch.
    let replacement = open_watch(&router, &mut device, "q-cc-replace", &session).await;
    assert_eq!(router.active_watch_ids(), vec![replacement]);
}

#[tokio::test]
async fn a_channel_expiry_releases_its_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-ce-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    // A disconnected Device never sends another request, so expiry (not a
    // later handshake) must be the path that releases its watch.
    router.expire_channel_for_test("channel-1");
    router.prune_expired();
    assert_eq!(router.channel_count(), 0);
    assert!(
        router.active_watch_ids().is_empty(),
        "channel expiry must release its watch"
    );
}

#[tokio::test]
async fn a_sibling_send_does_not_close_a_live_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-ss-watch", &session).await;

    // A second connection for the same Device may carry ordinary queries, but
    // it must not reclaim the channel that owns the observation.
    reconnect(&router, &mut device, "channel-2").await;
    assert_eq!(router.channel_count(), 2);
    assert!(router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));

    query(
        &router,
        &mut device,
        "q-ss-ping",
        RequestPayload {
            payload: Some(request_payload::Payload::Ping(Ping {
                client_time_unix_ms: 1,
            })),
        },
    )
    .await;

    assert_eq!(
        router.active_watch_ids(),
        vec![watch_id],
        "a send on a sibling channel must not kill the watch"
    );
}

#[tokio::test]
async fn an_idle_sibling_channel_is_reclaimed() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;

    reconnect(&router, &mut device, "channel-2").await;

    assert_eq!(router.channel_count(), 1);
    assert!(!router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));
}

#[tokio::test]
async fn closing_a_channel_releases_its_watch_permit() {
    let (hub, router, mut device) = fixture_with_limits(crate::IsolationConfig {
        max_watches_per_instance: 1,
        ..Default::default()
    })
    .await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-pr-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    router.close_channel_for_test("channel-1");
    for _ in 0..100 {
        if router.active_watch_ids().is_empty() {
            break;
        }
        tokio::time::sleep(Duration::from_millis(10)).await;
    }
    assert!(
        router.active_watch_ids().is_empty(),
        "closing the owner removes its watch"
    );

    // The only watch permit must be available again without a Hub restart.
    reconnect(&router, &mut device, "channel-2").await;
    let replacement = open_watch(&router, &mut device, "q-pr-replace", &session).await;
    assert_eq!(router.active_watch_ids(), vec![replacement]);
}

#[tokio::test]
async fn a_broker_reconnect_drops_channels_and_watches() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch_id = open_watch(&router, &mut device, "q-br-watch", &session).await;
    assert_eq!(router.active_watch_ids(), vec![watch_id]);

    // The MQTT loop calls this before every replacement broker connection.
    router.reset_connection();
    assert_eq!(router.channel_count(), 0);
    assert!(
        router.active_watch_ids().is_empty(),
        "a broker reconnect must not revive an old watch"
    );
    let stale = query_host(
        &router,
        &mut device,
        "q-br-stale",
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
        stale.error_code,
        whalerein_proto::ErrorCode::Unauthorized as i32
    );
}

#[tokio::test]
async fn a_replacement_watch_supersedes_the_previous_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-rw-first", &session).await;
    let second = open_watch(&router, &mut device, "q-rw-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(
        router.active_watch_ids(),
        vec![second.clone()],
        "a new watch for the Device session replaces the superseded watch"
    );

    // The superseded id is inert: unwatching it cannot remove the live watch.
    close_watch(&router, &mut device, "q-rw-stale", &first).await;
    assert_eq!(router.active_watch_ids(), vec![second.clone()]);

    let check = query(
        &router,
        &mut device,
        "q-rw-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions {
                    session_id: session,
                },
            )),
        },
    )
    .await;
    let response_payload::Payload::VersionChecks(versions) = check.payload.unwrap() else {
        panic!("version checks");
    };
    assert_eq!(versions.checks[0].watch_id, second);
}

#[tokio::test]
async fn receive_advertisements_use_fresh_monotonic_generations() {
    let (_hub, router, mut device) = fixture().await;
    establish(&router, &mut device).await;
    let first = device
        .ready
        .as_ref()
        .and_then(|ready| ready.receive.as_ref())
        .map(|receive| receive.connection_generation)
        .expect("channel ready carries a receive advertisement");
    assert!(first > 1, "a receive generation is never the literal 1");

    reconnect(&router, &mut device, "channel-2").await;
    let second = device
        .ready
        .as_ref()
        .and_then(|ready| ready.receive.as_ref())
        .map(|receive| receive.connection_generation)
        .expect("channel ready carries a receive advertisement");
    assert!(
        second > first,
        "a reconnect must advertise a fresh monotonic generation"
    );
}

#[tokio::test]
async fn a_superseded_watch_cannot_keep_a_permit() {
    let (hub, router, mut device) = fixture_with_limits(crate::IsolationConfig {
        max_watches_per_instance: 1,
        ..Default::default()
    })
    .await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-permit-first", &session).await;
    let second = open_watch(&router, &mut device, "q-permit-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(router.active_watch_ids(), vec![second]);
}

#[tokio::test]
async fn a_cross_channel_watch_replacement_returns_the_old_channel_to_idle() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let first = open_watch(&router, &mut device, "q-xch-first", &session).await;

    // A live watch keeps its sibling channel alive across a reconnect.
    reconnect(&router, &mut device, "channel-2").await;
    assert!(router.has_channel("channel-1"));
    assert_eq!(
        router.channel_state_for_test("channel-1"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );

    // Moving the watch to the replacement channel supersedes the old entry;
    // the old channel must become idle and therefore reclaimable.
    let second = open_watch(&router, &mut device, "q-xch-second", &session).await;
    assert_ne!(first, second);
    assert_eq!(
        router.channel_state_for_test("channel-1"),
        Some(crate::runtime::channel::ChannelState::Idle)
    );
    assert_eq!(
        router.channel_state_for_test("channel-2"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );

    // A later handshake reclaims the now-idle old channel, while the channel
    // that still owns the watch survives.
    reconnect(&router, &mut device, "channel-3").await;
    assert!(!router.has_channel("channel-1"));
    assert!(router.has_channel("channel-2"));
    assert_eq!(
        router.channel_state_for_test("channel-2"),
        Some(crate::runtime::channel::ChannelState::Watching)
    );
}

#[tokio::test]
async fn watch_replacements_are_reported_and_counted() {
    use crate::observe::metrics::HubMetrics;

    let (hub, router, mut device) = fixture().await;
    let metrics = Arc::new(HubMetrics::new());
    router.set_hub_metrics(Arc::clone(&metrics));
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;

    let first = open_watch(&router, &mut device, "q-count-first", &session).await;
    let second = open_watch(&router, &mut device, "q-count-second", &session).await;
    assert_ne!(first, second);

    let (_, watches) = router.channel_summaries();
    assert_eq!(watches.len(), 1);
    assert_eq!(watches[0].id, second);
    assert_eq!(watches[0].replacements, 1);
    assert!(
        metrics
            .render_prometheus()
            .contains("whalerein_hub_watch_replacements_total 1"),
        "one superseded watch is counted once:\n{}",
        metrics.render_prometheus()
    );
}

#[tokio::test]
async fn check_versions_accepts_an_uppercase_session_id() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let session = only_session(&router, &mut device).await;
    let watch = open_watch(&router, &mut device, "q-upper-watch", &session).await;

    let upper = session.to_ascii_uppercase();
    let response = query(
        &router,
        &mut device,
        "q-upper-check",
        RequestPayload {
            payload: Some(request_payload::Payload::CheckVersions(
                whalerein_proto::CheckVersions { session_id: upper },
            )),
        },
    )
    .await;
    let response_payload::Payload::VersionChecks(checks) = response.payload.unwrap() else {
        panic!("version checks");
    };
    assert_eq!(checks.checks[0].watch_id, watch);
}

#[tokio::test]
async fn watch_events_are_sealed_for_the_device_channel() {
    use chacha20poly1305::aead::{Aead, Payload as AeadPayload};
    use chacha20poly1305::{ChaCha20Poly1305, KeyInit, Nonce};

    let channel = Arc::new(crate::transport::crypto::SecureChannel::new(
        "channel-1",
        ChannelKeys::from_split(([1u8; 32], [2u8; 32])),
    ));
    let (outbox, mut published) = tokio::sync::mpsc::unbounded_channel();
    let (events, receiver) = tokio::sync::mpsc::channel(4);
    let (_cancel, cancel_rx) = tokio::sync::oneshot::channel();
    let session = crate::PublicSessionId::from_hex("0123456789abcdef0123456789abcdef").unwrap();
    let key = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: session.as_str().to_string(),
    };
    tokio::spawn(super::run_watch(
        receiver,
        cancel_rx,
        super::WatchContext {
            registry: Arc::new(crate::runtime::channel::ChannelRegistry::new()),
            outbox,
            channel: Arc::clone(&channel),
            host_id: "host-1".into(),
            device_id: PHONE.into(),
            watch_id: "watch-1".into(),
            session: key.clone(),
            identity: HostIdentity::generate(),
            authority: "authority".into(),
            instance: "instance".into(),
            session_authorities: Arc::new(std::sync::Mutex::new(std::collections::HashMap::new())),
        },
    ));
    events
        .send(crate::RoutedEvent::HistoryBatch {
            session: session.clone(),
            from: None,
            messages: vec![crate::HistoryMessage {
                message_id: "m1".into(),
                role: "assistant".into(),
                text: "streamed".into(),
                blocks: Vec::new(),
            }],
            cursor: crate::HistoryCursor("cursor-1".into()),
        })
        .await
        .unwrap();

    let envelope = take_envelope(
        tokio::time::timeout(std::time::Duration::from_secs(2), published.recv())
            .await
            .unwrap()
            .unwrap(),
    );
    let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
        host_id: "host-1",
        device_id: PHONE,
        channel_id: "channel-1",
        created_at_unix_ms: envelope.created_at_unix_ms,
    });
    let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
    let plaintext = cipher
        .decrypt(
            Nonce::from_slice(&envelope.nonce),
            AeadPayload {
                msg: &envelope.ciphertext,
                aad: &aad,
            },
        )
        .unwrap();
    let payload = whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap();
    let update = payload.update.unwrap();
    assert_eq!(update.watch_id, "watch-1");
    assert_eq!(update.session.as_ref().unwrap(), &key);
    let whalerein_proto::session_update::Payload::History(batch) = update.payload.unwrap() else {
        panic!("history update");
    };
    assert_eq!(batch.to_cursor, "cursor-1");
    assert_eq!(batch.projection_id, "whalerein/hub/v1");
    let message = batch.changes[0].message.as_ref().unwrap();
    assert_eq!(message.role, whalerein_proto::MessageRole::Assistant as i32);
    assert!(matches!(
        message.blocks[0].content,
        Some(whalerein_proto::content_block::Content::Text(_))
    ));

    let decrypt = |envelope: &whalerein_proto::EventEnvelope| {
        let aad = crate::transport::crypto::event_aad(&crate::transport::crypto::EventAad {
            host_id: "host-1",
            device_id: PHONE,
            channel_id: "channel-1",
            created_at_unix_ms: envelope.created_at_unix_ms,
        });
        let cipher = ChaCha20Poly1305::new_from_slice(&[2u8; 32]).unwrap();
        let plaintext = cipher
            .decrypt(
                Nonce::from_slice(&envelope.nonce),
                AeadPayload {
                    msg: &envelope.ciphertext,
                    aad: &aad,
                },
            )
            .unwrap();
        whalerein_proto::EventPayload::decode(plaintext.as_slice()).unwrap()
    };

    let live = [
        crate::LiveUpdate::Started { turn: 1, step: 1 },
        crate::LiveUpdate::Delta {
            block_id: "reasoning-0".into(),
            kind: crate::LiveBlockKind::Reasoning,
            text: "think".into(),
        },
        crate::LiveUpdate::Reset {
            block_id: "reasoning-0".into(),
            kind: crate::LiveBlockKind::Reasoning,
            text: "thought".into(),
        },
        crate::LiveUpdate::Delta {
            block_id: "text-1".into(),
            kind: crate::LiveBlockKind::Text,
            text: "answer".into(),
        },
        crate::LiveUpdate::Ended {
            committed: true,
            committed_seq: Some(4),
        },
    ];
    for update in live {
        events
            .send(crate::RoutedEvent::Live {
                session: session.clone(),
                attempt: "attempt-1".into(),
                update,
            })
            .await
            .unwrap();
        let envelope = take_envelope(published.recv().await.unwrap());
        let payload = decrypt(&envelope);
        let whalerein_proto::session_update::Payload::Live(frame) =
            payload.update.unwrap().payload.unwrap()
        else {
            panic!("live update");
        };
        assert_eq!(frame.attempt.as_ref().unwrap().attempt_id, "attempt-1");
        assert_eq!(frame.first_seq, frame.last_seq);
    }

    events
        .send(crate::RoutedEvent::HistoryReset {
            session: session.clone(),
            reason: "projection changed".into(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let whalerein_proto::session_update::Payload::Reset(reset) =
        payload.update.unwrap().payload.unwrap()
    else {
        panic!("reset update");
    };
    assert_eq!(reset.reason, "projection changed");

    events
        .send(crate::RoutedEvent::SessionWithdrawn {
            instance: "i".into(),
            session: session.clone(),
        })
        .await
        .unwrap();
    let envelope = take_envelope(published.recv().await.unwrap());
    let payload = decrypt(&envelope);
    let closed = payload.watch_closed.unwrap();
    assert_eq!(closed.watch_id, "watch-1");
    assert_eq!(closed.reason, "session_withdrawn");
}

#[tokio::test]
async fn version_checks_follow_the_active_watch() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
    establish(&router, &mut device).await;
    let sessions = query(
        &router,
        &mut device,
        "q-v-list",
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
    let check = || RequestPayload {
        payload: Some(request_payload::Payload::CheckVersions(
            whalerein_proto::CheckVersions {
                session_id: session.clone(),
            },
        )),
    };
    let before = query_host(&router, &mut device, "q-v-none", check()).await;
    assert_eq!(
        before.error_code,
        whalerein_proto::ErrorCode::NotFound as i32
    );

    let ready = query(
        &router,
        &mut device,
        "q-v-watch",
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
    let response_payload::Payload::WatchReady(ready) = ready.payload.unwrap() else {
        panic!("watch ready");
    };
    let versions = query(&router, &mut device, "q-v-check", check()).await;
    let response_payload::Payload::VersionChecks(versions) = versions.payload.unwrap() else {
        panic!("version checks");
    };
    let first = &versions.checks[0];
    assert_eq!(first.watch_id, ready.watch_id);
    assert_eq!(first.projection_id, "whalerein/hub/v1");
    assert!(!first.live_epoch.is_empty());
}

#[tokio::test]
async fn session_info_and_model_reads_are_served() {
    let (hub, router, mut device) = fixture().await;
    attach_shared(&hub, "reg-a").await;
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
    assert!(matches!(
        model.payload,
        Some(response_payload::Payload::SessionModel(_))
    ));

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
async fn a_watched_approval_is_listed_with_its_instance() {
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
            expires_at_unix_ms: crate::util::now_unix_ms() + 60_000,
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
    assert_eq!(list.approvals[0].instance_id, instance.public_id);
    assert_eq!(
        list.approvals[0].review_availability,
        whalerein_proto::ApprovalReviewAvailability::ApprovalReviewUnavailable as i32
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

    let answer = query(
        &router,
        &mut device,
        "q-wq-answer",
        RequestPayload {
            payload: Some(request_payload::Payload::AnswerQuestion(
                whalerein_proto::AnswerQuestion {
                    session_id: session,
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
                },
            )),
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
}

#[tokio::test]
async fn a_failed_result_upload_falls_back_to_inline() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    let (hub, router, mut device) = fixture().await;
    let history = (0..300)
        .map(|index| crate::HistoryMessage {
            message_id: format!("m{index}"),
            role: "user".into(),
            text: "x".repeat(120),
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
    assert_eq!(page.batch.unwrap().changes.len(), 300);
    server.await.unwrap();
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
        message_id: "m".into(),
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
    let blocks = history_blocks(message, &|_| "sealed".into());
    assert_eq!(blocks.len(), 4);
    assert!(matches!(
        blocks[0].content,
        Some(whalerein_proto::content_block::Content::Reasoning(_))
    ));
    assert!(matches!(
        blocks[1].content,
        Some(whalerein_proto::content_block::Content::ToolActivity(_))
    ));
    assert!(matches!(
        blocks[2].content,
        Some(whalerein_proto::content_block::Content::Notice(_))
    ));
    assert!(matches!(
        blocks[3].content,
        Some(whalerein_proto::content_block::Content::Attachment(_))
    ));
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
fn send_rejects_more_than_four_or_non_image_attachments() {
    use request_payload::Payload;
    let images = (0..5)
        .map(|_| whalerein_proto::ImageInput {
            media_type: "image/png".into(),
            name: "a.png".into(),
            data: vec![1],
        })
        .collect();
    assert!(
        super::map_operation(Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            images,
        }))
        .is_err()
    );
    assert!(
        super::map_operation(Payload::SendMessage(whalerein_proto::SendMessage {
            session_id: "0".repeat(32),
            text: "hello".into(),
            delivery_mode: whalerein_proto::DeliveryMode::StartIfIdle as i32,
            images: vec![whalerein_proto::ImageInput {
                media_type: "text/plain".into(),
                name: "a.txt".into(),
                data: vec![1],
            }],
        }))
        .is_err()
    );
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
        .history_response(&receipt, "device", false, 10, 0, Some("m1"))
        .is_ok());
    assert!(router
        .history_response(&receipt, "device", false, 10, 0, Some("missing"))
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
fn delivery_modes_follow_the_native_queue_surface() {
    let with_queue = super::source_capabilities(&["read_history".into(), "queue_list".into()]);
    assert_eq!(with_queue.delivery_modes.len(), 3);
    let without_queue = super::source_capabilities(&["read_history".into()]);
    assert_eq!(
        without_queue.delivery_modes,
        vec![whalerein_proto::DeliveryMode::StartIfIdle as i32]
    );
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
        .history_response(&receipt, "device", true, 10, 0, None)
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
        .history_response(&receipt, "device", true, 10, 128, None)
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

#[tokio::test]
async fn attachment_open_stages_one_encrypted_object() {
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};
    use crate::StoreKind;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    hub.admit_cloud_device(
        &device_id,
        crate::PublicKeyRef::from_public_key(b"phone"),
        Rights::FULL,
    )
    .unwrap();
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "A",
        "fp-a",
        StoreKind::Isolated,
    )
    .with_send()
    .with_session(synthetic_session("native-1", "One", true, true, None))
    .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let session_id = hub
        .sessions(&device_id, &instance.public_id)
        .unwrap()
        .sessions[0]
        .session_id
        .as_str()
        .to_string();
    let router = HostRouter::new(hub, "host-1", HostIdentity::generate());
    let scope = router
        .attachment_scope(
            device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&session_id).unwrap()),
            Some(instance.public_id.as_str()),
        )
        .unwrap();
    let handle = router.seal_attachment(
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "att-1".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        },
    );

    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..4 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            let response = match index {
                0 => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
                1 | 3 => {
                    "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                        .to_string()
                }
                _ => {
                    let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                    format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
                }
            };
            stream.write_all(response.as_bytes()).await.unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    router.set_access(crate::transport::access::AccessClient::new(format!(
        "http://{address}"
    )));
    let response = router
        .attachment_open(
            &device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.clone(),
                }),
                attachment_ref: handle.clone(),
            },
        )
        .await
        .unwrap();
    let Some(response_payload::Payload::OpenAttachmentResult(result)) = response.payload else {
        panic!("open")
    };
    let object = result.attachment.unwrap().object.unwrap();
    assert_eq!(object.plaintext_bytes, 5);
    assert_eq!(object.key.len(), 32);
    // The native bridge frame budget is 256 KiB, so one pull stays at 128 KiB.
    assert!(adapter.max_pull_bytes("reg-a") > 0);
    assert!(adapter.max_pull_bytes("reg-a") <= 128 * 1024);
    let cached = router
        .attachment_open(
            &device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.clone(),
                }),
                attachment_ref: handle,
            },
        )
        .await
        .unwrap();
    assert!(matches!(
        cached.payload,
        Some(response_payload::Payload::OpenAttachmentResult(_))
    ));
    assert_eq!(server.await.unwrap().len(), 4);
}

#[test]
fn attachment_aad_is_domain_separated() {
    assert_eq!(
        super::attachment_aad(&[1, 2], 7),
        b"whalerein/attachment/v4|0102|7".to_vec()
    );
    assert_eq!(super::sha256_bytes(b"x").len(), 32);
}

#[test]
fn attachment_ttl_defaults_to_twelve_hours_and_is_env_overridable() {
    assert_eq!(super::ATTACHMENT_OBJECT_TTL_MS, 12 * 60 * 60 * 1000);
    assert_eq!(
        super::parse_attachment_ttl(None).unwrap(),
        12 * 60 * 60 * 1000
    );
    assert_eq!(
        super::parse_attachment_ttl(Some("60000")).unwrap(),
        60_000,
        "an operator override wins"
    );
    assert_eq!(
        super::parse_attachment_ttl(Some(" ")).unwrap(),
        super::ATTACHMENT_OBJECT_TTL_MS
    );
    assert!(super::parse_attachment_ttl(Some("0")).is_err());
    assert!(super::parse_attachment_ttl(Some("-1")).is_err());
    assert!(
        super::parse_attachment_ttl(Some("1")).is_err(),
        "a one-millisecond lifetime is rejected as absurd"
    );
    assert!(super::parse_attachment_ttl(Some("1000")).is_err());
    assert!(super::parse_attachment_ttl(Some("not-a-number")).is_err());
    assert!(super::parse_attachment_ttl(Some("999999999999")).is_err());
    assert_eq!(
        super::parse_attachment_max_bytes(None).unwrap(),
        32 * 1024 * 1024
    );
    assert_eq!(
        super::parse_attachment_max_bytes(Some("1024")).unwrap(),
        1024
    );
    assert!(super::parse_attachment_max_bytes(Some("0")).is_err());
    assert!(super::parse_attachment_max_bytes(Some("-1")).is_err());
    assert!(super::parse_attachment_max_bytes(Some("x")).is_err());
    assert_eq!(
        super::attachment_min_remaining_ms(super::ATTACHMENT_OBJECT_TTL_MS),
        5 * 60 * 1000,
        "the default margin is five minutes"
    );
    assert_eq!(
        super::attachment_min_remaining_ms(1_000),
        999,
        "the margin never swallows the whole lifetime"
    );
}

#[test]
fn attachment_policy_keeps_chunks_within_the_object() {
    for size in [0u64, 1, 5, 128 * 1024, 8 * 1024 * 1024, 9 * 1024 * 1024] {
        let policy = super::attachment_policy(size);
        assert_eq!(policy.max_total_bytes, size.max(1));
        assert!(policy.max_chunk_bytes >= 1);
        assert!(policy.max_chunk_bytes as u64 <= policy.max_total_bytes);
        assert_eq!(
            policy.max_chunk_bytes,
            size.clamp(1, 8 * 1024 * 1024) as u32
        );
    }
    assert_eq!(super::attachment_policy(5).max_chunk_bytes, 5);
    assert_eq!(
        super::attachment_policy(64 * 1024 * 1024).max_chunk_bytes,
        8 * 1024 * 1024
    );
}

struct AttachmentFixture {
    dir: tempfile::TempDir,
    hub: Arc<Hub>,
    router: HostRouter,
    identity: HostIdentity,
    device_id: DeviceId,
    session_id: String,
    instance: String,
    handle: String,
    adapter: Arc<SyntheticAdapter>,
}

impl AttachmentFixture {
    fn database(&self) -> std::path::PathBuf {
        self.dir.path().join("hub").join("hub-state.sqlite")
    }

    async fn open(
        &self,
    ) -> Result<whalerein_proto::AttachmentMetadata, (whalerein_proto::ErrorCode, String)> {
        open_attachment_metadata(
            &self.router,
            &self.device_id,
            &self.session_id,
            &self.handle,
        )
        .await
    }

    /// Mint a fresh sealed handle for the same native attachment, as a fresh
    /// history read does.
    fn reseal(&self, bytes: Option<u64>) -> String {
        let scope = self
            .router
            .attachment_scope(
                self.device_id.as_str(),
                Some(&crate::PublicSessionId::from_hex(&self.session_id).unwrap()),
                None,
            )
            .unwrap();
        self.router.seal_attachment(
            &scope,
            &crate::NativeAttachmentRef {
                attachment_id: "att-1".into(),
                media_type: "text/plain".into(),
                width: None,
                height: None,
                bytes,
                name: None,
            },
        )
    }
}

async fn attachment_fixture() -> AttachmentFixture {
    attachment_fixture_with_media("text/plain").await
}

async fn attachment_fixture_with_media(media_type: &str) -> AttachmentFixture {
    attachment_fixture_with_store(crate::StoreKind::Isolated, true, None, false, media_type).await
}

async fn attachment_fixture_with_store(
    store: crate::StoreKind,
    scope_proved: bool,
    scope_store: Option<&str>,
    consent: bool,
    media_type: &str,
) -> AttachmentFixture {
    attachment_fixture_full(
        store,
        scope_proved,
        scope_store,
        consent,
        media_type,
        None,
        false,
    )
    .await
}

async fn attachment_fixture_full(
    store: crate::StoreKind,
    scope_proved: bool,
    scope_store: Option<&str>,
    consent: bool,
    media_type: &str,
    declared_size: Option<u64>,
    pull_error: bool,
) -> AttachmentFixture {
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};

    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    hub.set_authority(
        AuthorityId::cloud("acct", "ws").unwrap(),
        ServiceMode::Cloud,
    )
    .unwrap();
    let device_id = DeviceId::parse(PHONE).unwrap();
    hub.admit_cloud_device(
        &device_id,
        crate::PublicKeyRef::from_public_key(b"phone"),
        Rights::FULL,
    )
    .unwrap();
    let spec = SyntheticInstanceSpec::new("reg-a", "A", "fp-a", store)
        .with_send()
        .with_session(synthetic_session(
            "native-1",
            "One",
            scope_proved,
            true,
            scope_store,
        ));
    let spec = if pull_error {
        spec.with_attachment_pull_error("att-1", media_type, "note.txt", b"hello".to_vec())
    } else {
        match declared_size {
            Some(declared) => spec.with_attachment_declared_size(
                "att-1",
                media_type,
                "note.txt",
                b"hello".to_vec(),
                declared,
            ),
            None => spec.with_attachment("att-1", media_type, "note.txt", b"hello".to_vec()),
        }
    };
    let adapter = Arc::new(SyntheticAdapter::new(vec![spec]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    if consent {
        hub.set_store_consent(scope_store.expect("consent store"), true)
            .unwrap();
    }
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let session_id = hub
        .sessions(&device_id, &instance.public_id)
        .unwrap()
        .sessions[0]
        .session_id
        .as_str()
        .to_string();
    let identity = HostIdentity::generate();
    let router = HostRouter::new(hub.clone(), "host-1", identity.clone());
    let scope = router
        .attachment_scope(
            device_id.as_str(),
            Some(&crate::PublicSessionId::from_hex(&session_id).unwrap()),
            Some(instance.public_id.as_str()),
        )
        .unwrap();
    let handle = router.seal_attachment(
        &scope,
        &crate::NativeAttachmentRef {
            attachment_id: "att-1".into(),
            media_type: "text/plain".into(),
            width: None,
            height: None,
            bytes: None,
            name: None,
        },
    );
    AttachmentFixture {
        dir,
        hub,
        router,
        identity,
        device_id,
        session_id,
        instance: instance.public_id.clone(),
        handle,
        adapter,
    }
}

async fn open_attachment_metadata(
    router: &HostRouter,
    device_id: &DeviceId,
    session_id: &str,
    handle: &str,
) -> Result<whalerein_proto::AttachmentMetadata, (whalerein_proto::ErrorCode, String)> {
    let response = router
        .attachment_open(
            device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: session_id.to_string(),
                }),
                attachment_ref: handle.to_string(),
            },
        )
        .await?;
    let Some(response_payload::Payload::OpenAttachmentResult(result)) = response.payload else {
        panic!("open attachment response is missing")
    };
    result.attachment.ok_or((
        whalerein_proto::ErrorCode::Internal,
        "attachment metadata is missing".into(),
    ))
}

fn attachment_access_response(index: usize) -> String {
    match index % 3 {
        0 => {
            let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
        }
        1 => {
            "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
        }
        _ => {
            let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
            format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
        }
    }
}

/// Serve exactly `count` Access requests, routing reserve, upload, finish,
/// verify and delete by method and path. Runs out of requests on purpose so a
/// test can prove an upload did not happen.
async fn serve_fixed_attachment_access(
    count: usize,
) -> (
    crate::transport::access::AccessClient,
    tokio::task::JoinHandle<usize>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let Some(request) = read_http_request(&mut stream).await else {
                break;
            };
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let response = if method == "POST" && path == "/v1/relay/objects" {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else if path.ends_with("/verify") || method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else if method == "DELETE" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                break;
            }
            let _ = stream.shutdown().await;
        }
        count
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        server,
    )
}

/// Serve exactly `count` Access requests and return every raw request so a
/// test can inspect the signed expiry.
async fn serve_recorded_attachment_access(
    count: usize,
) -> (
    crate::transport::access::AccessClient,
    tokio::task::JoinHandle<Vec<String>>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        let mut requests = Vec::new();
        for index in 0..count {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let read = stream.read(&mut buffer).await.unwrap();
            requests.push(String::from_utf8_lossy(&buffer[..read]).to_string());
            stream
                .write_all(attachment_access_response(index).as_bytes())
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
        requests
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        server,
    )
}

fn request_body(request: &str) -> &str {
    request
        .split_once("\r\n\r\n")
        .map(|(_, body)| body)
        .unwrap_or_default()
}

/// Build one cacheable metadata value without uploading anything. The payload
/// expiry is deliberately independent of the row expiry so a test can prove
/// which one the cache checks.
fn cached_attachment_metadata(
    session: &whalerein_proto::SessionKey,
    expires_at_unix_ms: i64,
    payload_expires_at_unix_ms: i64,
) -> whalerein_proto::AttachmentMetadata {
    whalerein_proto::AttachmentMetadata {
        session: Some(session.clone()),
        attachment_ref: "stale-reference".into(),
        media_type: "text/plain".into(),
        name: "note.txt".into(),
        size: 5,
        policy: Some(super::attachment_policy(5)),
        transfer_id: "0123456789abcdef0123456789abcdef".into(),
        expires_at_unix_ms,
        object: Some(whalerein_proto::AttachmentObject {
            object: Some(whalerein_proto::PayloadReference {
                object_id: "0123456789abcdef0123456789abcdef".into(),
                owner_node_id: "access".into(),
                ciphertext_bytes: 32,
                sha256: vec![3; 32],
                expires_at_unix_ms: payload_expires_at_unix_ms,
                purpose: whalerein_proto::PayloadPurpose::AttachmentPart as i32,
            }),
            key: Vec::new(),
            nonce: vec![7; 7],
            plaintext_sha256: vec![8; 32],
            plaintext_bytes: 5,
        }),
    }
}

fn cached_attachment_metadata_with_object(
    session: &whalerein_proto::SessionKey,
    object_id: &str,
    expires_at_unix_ms: i64,
    payload_expires_at_unix_ms: i64,
) -> whalerein_proto::AttachmentMetadata {
    let mut metadata =
        cached_attachment_metadata(session, expires_at_unix_ms, payload_expires_at_unix_ms);
    if let Some(object) = metadata.object.as_mut() {
        if let Some(reference) = object.object.as_mut() {
            reference.object_id = object_id.to_string();
        }
    }
    metadata
}

fn fixture_native(bytes: Option<u64>) -> crate::NativeAttachmentRef {
    crate::NativeAttachmentRef {
        attachment_id: "att-1".into(),
        media_type: "text/plain".into(),
        width: None,
        height: None,
        bytes,
        name: None,
    }
}

/// Serve Access requests until aborted, delaying each reply so concurrent opens
/// overlap. Returns the accepted request count.
async fn serve_counting_attachment_access(
    delay: Duration,
) -> (
    crate::transport::access::AccessClient,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let counter = Arc::new(AtomicUsize::new(0));
    let accepted = counter.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let index = accepted.fetch_add(1, Ordering::SeqCst);
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await;
            tokio::time::sleep(delay).await;
            if stream
                .write_all(attachment_access_response(index).as_bytes())
                .await
                .is_err()
            {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        counter,
        server,
    )
}

fn contains_bytes(haystack: &[u8], needle: &[u8]) -> bool {
    !needle.is_empty()
        && haystack
            .windows(needle.len())
            .any(|window| window == needle)
}

fn find_bytes(haystack: &[u8], needle: &[u8]) -> Option<usize> {
    haystack
        .windows(needle.len())
        .position(|window| window == needle)
}

/// Read one complete HTTP/1.1 request, including its declared body bytes.
///
/// The attachment PUT carries binary ciphertext, so the fake Access server below
/// must not round-trip the request through UTF-8.
async fn read_http_request(stream: &mut tokio::net::TcpStream) -> Option<Vec<u8>> {
    let mut request = Vec::new();
    let mut chunk = vec![0u8; 16 * 1024];
    loop {
        let read = stream.read(&mut chunk).await.ok()?;
        if read == 0 {
            return None;
        }
        request.extend_from_slice(&chunk[..read]);
        let Some(headers_end) = find_bytes(&request, b"\r\n\r\n") else {
            continue;
        };
        let headers = String::from_utf8_lossy(&request[..headers_end]);
        let content_length = headers
            .lines()
            .find_map(|line| {
                let (name, value) = line.split_once(':')?;
                if !name.eq_ignore_ascii_case("content-length") {
                    return None;
                }
                value.trim().parse::<usize>().ok()
            })
            .unwrap_or(0);
        if request.len() >= headers_end + 4 + content_length {
            return Some(request);
        }
    }
}

fn request_body_bytes(request: &[u8]) -> &[u8] {
    let body_start = find_bytes(request, b"\r\n\r\n").expect("request headers") + 4;
    &request[body_start..]
}

/// Serve Access requests until aborted, recording every raw request. The
/// recorded PUT body is the exact ciphertext a Device/Core would fetch. The
/// server binds each object to its reserving device like real Access.
async fn serve_recording_attachment_access() -> (
    crate::transport::access::AccessClient,
    Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    serve_owned_attachment_access(204).await
}

/// The request line of one raw recorded HTTP request.
fn recorded_request_line(request: &[u8]) -> &str {
    let end = find_bytes(request, b"\r\n").unwrap_or(request.len());
    std::str::from_utf8(&request[..end]).unwrap_or_default()
}

fn recorded_request_path(request: &[u8]) -> &str {
    recorded_request_line(request)
        .split_whitespace()
        .nth(1)
        .unwrap_or_default()
}

/// One Host-origin request header from a raw HTTP/1.1 request.
fn request_header(request: &[u8], name: &str) -> Option<String> {
    let headers_end = find_bytes(request, b"\r\n\r\n")?;
    let headers = String::from_utf8_lossy(&request[..headers_end]);
    headers.lines().skip(1).find_map(|line| {
        let (key, value) = line.split_once(':')?;
        key.eq_ignore_ascii_case(name)
            .then(|| value.trim().to_string())
    })
}

/// Device-bound object ownership as real Access enforces it: a reservation
/// belongs to exactly one device and a foreign device gets 403.
#[derive(Default)]
struct FakeObjectOwners {
    owners: std::collections::HashMap<String, String>,
}

impl FakeObjectOwners {
    fn reserve(&mut self, object_id: &str, device_id: &str) {
        self.owners
            .insert(object_id.to_string(), device_id.to_string());
    }

    fn allows(&self, request: &[u8]) -> bool {
        let Some(object_id) = recorded_object_id(request) else {
            return true;
        };
        let Some(owner) = self.owners.get(&object_id) else {
            return true;
        };
        request_header(request, "WhaleRein-Device-Id").as_deref() == Some(owner.as_str())
    }
}

/// Object id named by `/v1/relay/objects/{id}...` or `PUT {id}`.
fn recorded_object_id(request: &[u8]) -> Option<String> {
    let path = recorded_request_path(request);
    let rest = path.strip_prefix("/v1/relay/objects/")?;
    let id = rest.split('/').next()?;
    (!id.is_empty()).then(|| id.to_string())
}

/// Serve Access requests until aborted with device-bound reservations and a
/// unique object id per reserve. Any request that names an object from a
/// different device fails with 403 exactly like real Access.
async fn serve_owned_attachment_access(
    verify_status: u16,
) -> (
    crate::transport::access::AccessClient,
    Arc<std::sync::Mutex<Vec<Vec<u8>>>>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let requests = Arc::new(std::sync::Mutex::new(Vec::new()));
    let recorded = requests.clone();
    let server = tokio::spawn(async move {
        let mut owners = FakeObjectOwners::default();
        let mut next_object = 0u64;
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some(request) = read_http_request(&mut stream).await else {
                return;
            };
            recorded.lock().unwrap().push(request.clone());
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let is_reserve = method == "POST" && path == "/v1/relay/objects";
            let response = if is_reserve {
                let body: serde_json::Value =
                    serde_json::from_slice(request_body_bytes(&request)).unwrap_or_default();
                let device = body
                    .get("deviceId")
                    .and_then(serde_json::Value::as_str)
                    .unwrap_or_default()
                    .to_string();
                next_object += 1;
                let object_id = format!("{next_object:032x}");
                owners.reserve(&object_id, &device);
                let body = format!(
                    r#"{{"objectId":"{object_id}","ownerNodeId":"access","uploadPath":"/v1/relay/objects/{object_id}","maxBytes":5,"expiresAtUnixMs":"99"}}"#
                );
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else if !owners.allows(&request) {
                "HTTP/1.1 403 Forbidden\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/verify") {
                let reason = match verify_status {
                    204 => "No Content",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Internal Server Error",
                };
                format!(
                    "HTTP/1.1 {verify_status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
            } else if method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let object_id = recorded_object_id(&request).unwrap_or_default();
                let body = format!(r#"{{"objectId":"{object_id}","state":"ready"}}"#);
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else if path == "/v1/relay/attachments/fence" || method == "DELETE" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else {
                "HTTP/1.1 404 Not Found\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        requests,
        server,
    )
}

fn cache_hit_verify_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_path(request).ends_with("/verify"))
        .count()
}

fn fence_requests(requests: &[Vec<u8>]) -> Vec<&Vec<u8>> {
    requests
        .iter()
        .filter(|request| {
            recorded_request_line(request) == "POST /v1/relay/attachments/fence HTTP/1.1"
        })
        .collect()
}

fn delete_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_line(request).starts_with("DELETE "))
        .count()
}

fn reserve_requests(requests: &[Vec<u8>]) -> usize {
    requests
        .iter()
        .filter(|request| recorded_request_line(request) == "POST /v1/relay/objects HTTP/1.1")
        .count()
}

/// Serve attachment Access requests until aborted, answering every verify POST
/// with `verify_status`, every DELETE with success and every reserve POST with
/// a fixed ready object. Also reports reserve, verify and delete counts.
async fn serve_verifying_attachment_access(
    verify_status: u16,
) -> (
    crate::transport::access::AccessClient,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    Arc<AtomicUsize>,
    tokio::task::JoinHandle<()>,
) {
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let reserves = Arc::new(AtomicUsize::new(0));
    let verifies = Arc::new(AtomicUsize::new(0));
    let deletes = Arc::new(AtomicUsize::new(0));
    let reserve_counter = reserves.clone();
    let verify_counter = verifies.clone();
    let delete_counter = deletes.clone();
    let server = tokio::spawn(async move {
        loop {
            let Ok((mut stream, _)) = listener.accept().await else {
                return;
            };
            let Some(request) = read_http_request(&mut stream).await else {
                return;
            };
            let method = recorded_request_line(&request)
                .split_whitespace()
                .next()
                .unwrap_or_default();
            let path = recorded_request_path(&request);
            let response = if path.ends_with("/verify") {
                verify_counter.fetch_add(1, Ordering::SeqCst);
                let reason = match verify_status {
                    204 => "No Content",
                    404 => "Not Found",
                    409 => "Conflict",
                    _ => "Internal Server Error",
                };
                format!(
                    "HTTP/1.1 {verify_status} {reason}\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                )
            } else if path == "/v1/relay/attachments/fence" {
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else if method == "DELETE" {
                delete_counter.fetch_add(1, Ordering::SeqCst);
                "HTTP/1.1 200 OK\r\ncontent-length: 0\r\nconnection: close\r\n\r\n".to_string()
            } else if method == "PUT" {
                "HTTP/1.1 204 No Content\r\ncontent-length: 0\r\nconnection: close\r\n\r\n"
                    .to_string()
            } else if path.ends_with("/finish") {
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","state":"ready"}"#;
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            } else {
                reserve_counter.fetch_add(1, Ordering::SeqCst);
                let body = r#"{"objectId":"0123456789abcdef0123456789abcdef","ownerNodeId":"access","uploadPath":"/v1/relay/objects/0123456789abcdef0123456789abcdef","maxBytes":5,"expiresAtUnixMs":"99"}"#;
                format!("HTTP/1.1 200 OK\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}", body.len())
            };
            if stream.write_all(response.as_bytes()).await.is_err() {
                return;
            }
            let _ = stream.shutdown().await;
        }
    });
    (
        crate::transport::access::AccessClient::new(format!("http://{address}")),
        reserves,
        verifies,
        deletes,
        server,
    )
}

/// Decrypt one captured attachment object exactly as Core's `FrameReader` does:
/// STREAM frames keyed by the cached key and nonce, bound to the v4 AAD.
fn decrypt_like_core(metadata: &whalerein_proto::AttachmentMetadata, ciphertext: &[u8]) -> Vec<u8> {
    let object = metadata.object.as_ref().expect("attachment object");
    assert_eq!(object.key.len(), 32, "Core requires a 32-byte key");
    assert_eq!(
        object.nonce.len(),
        7,
        "Core routes 7-byte nonces to FrameReader"
    );
    assert_eq!(object.plaintext_bytes, metadata.size);
    assert_eq!(
        object
            .object
            .as_ref()
            .expect("payload reference")
            .ciphertext_bytes,
        ciphertext.len() as u64
    );
    let key: [u8; 32] = object.key.as_slice().try_into().unwrap();
    let nonce: [u8; 7] = object.nonce.as_slice().try_into().unwrap();
    let aad = super::attachment_aad(&nonce, metadata.size);
    let plaintext =
        crate::transport::attachment_stream::decrypt_frames(&key, &nonce, &aad, ciphertext)
            .expect("cached metadata opens the captured object");
    assert_eq!(plaintext.len() as u64, metadata.size);
    use sha2::Digest as _;
    let mut hasher = sha2::Sha256::new();
    hasher.update(&plaintext);
    assert_eq!(
        hasher.finalize().as_slice(),
        object.plaintext_sha256.as_slice()
    );
    // A different nonce in the AAD is exactly the failure Core reports when the
    // metadata does not belong to the object.
    let mut wrong_nonce = nonce;
    wrong_nonce[0] ^= 1;
    assert!(crate::transport::attachment_stream::decrypt_frames(
        &key,
        &wrong_nonce,
        &super::attachment_aad(&wrong_nonce, metadata.size),
        ciphertext,
    )
    .is_err());
    plaintext
}

#[tokio::test]
async fn attachment_cache_hit_survives_a_new_router() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access.clone());
    let first = fixture.open().await.unwrap();
    let key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(first.object.as_ref().unwrap().plaintext_bytes, 5);

    // A new router loses every in-memory cache entry; the durable store and the
    // Host identity must still satisfy the second open without an upload.
    let restarted = HostRouter::new(fixture.hub.clone(), "host-1", fixture.identity.clone());
    restarted.set_access(access);
    let second = open_attachment_metadata(
        &restarted,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, key);
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4
    );
}

#[tokio::test]
/// C1: a real SQLite restart, a new sealed reference and a cache hit.
async fn c1_restart_with_a_new_sealed_reference_hits_the_sqlite_cache_and_decrypts() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_recording_attachment_access().await;
    fixture.router.set_access(access.clone());

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    // A fresh history read after the restart names the same native occurrence
    // without needing a native open.
    let fresh = fixture.reseal(Some(5));
    assert_ne!(
        fresh, fixture.handle,
        "the restarted open uses a fresh handle"
    );
    let state_dir = fixture.dir.path().join("hub");
    let identity = fixture.identity.clone();
    let device_id = fixture.device_id.clone();
    let session_id = fixture.session_id.clone();

    // A real restart: release the single-writer state lock and open a brand-new
    // Hub on the same SQLite store. Only the durable cache row and the Host
    // identity carry over.
    drop(fixture.router);
    drop(fixture.hub);
    drop(fixture.adapter);
    let hub = Hub::open(HubConfig::new(&state_dir)).unwrap();
    // A real Host restart also reattaches its agent instance. The cache-hit
    // authorization path requires a live registration, so restore one before
    // opening the attachment again.
    use crate::synthetic::{session as synthetic_session, SyntheticAdapter, SyntheticInstanceSpec};
    let adapter = Arc::new(SyntheticAdapter::new(vec![SyntheticInstanceSpec::new(
        "reg-a",
        "A",
        "fp-a",
        crate::StoreKind::Isolated,
    )
    .with_send()
    .with_session(synthetic_session("native-1", "One", true, true, None))
    .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())]));
    hub.register_adapter(adapter.clone()).unwrap();
    let instance = hub
        .attach_candidate("synthetic", &adapter.candidate("reg-a").unwrap())
        .await
        .unwrap();
    hub.set_checked(&instance.public_id, true).unwrap();
    hub.refresh_inventory(&instance.public_id).await.unwrap();
    let router = HostRouter::new(hub.clone(), "host-1", identity);
    router.set_access(access);

    let second = open_attachment_metadata(&router, &device_id, &session_id, &fresh)
        .await
        .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);

    // Exactly the first materialization reached Access: reserve, PUT and
    // finish. The cache hit adds one separate verify POST and no new reserve,
    // PUT or finish.
    let captured = requests.lock().unwrap();
    assert_eq!(
        captured.len(),
        4,
        "a restart must not reserve or upload the object again"
    );
    assert_eq!(reserve_requests(&captured), 1, "one reserve");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "the cache hit verifies the payload"
    );
    assert!(
        captured[1].starts_with(b"PUT "),
        "the second recorded request is the ciphertext PUT"
    );
    assert_eq!(
        decrypt_like_core(&second, request_body_bytes(&captured[1])),
        b"hello"
    );
    let object = second.object.as_ref().unwrap();
    let reserve: serde_json::Value =
        serde_json::from_slice(request_body_bytes(&captured[0])).unwrap();
    let plain_hash = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        &object.plaintext_sha256,
    );
    let ciphertext_hash = base64::Engine::encode(
        &base64::engine::general_purpose::STANDARD,
        super::sha256_bytes(request_body_bytes(&captured[1])),
    );
    assert_eq!(reserve["sha256"], ciphertext_hash);
    assert_ne!(ciphertext_hash, plain_hash);
    for request in captured.iter() {
        let wire = String::from_utf8_lossy(request);
        assert!(!wire.contains(&plain_hash));
        assert!(!wire.contains("note.txt"));
        assert!(!wire.contains("text/plain"));
    }
    drop(captured);

    let connection =
        rusqlite::Connection::open(fixture.dir.path().join("hub/hub-state.sqlite")).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1);
    server.abort();
}

#[tokio::test]
async fn attachment_object_key_is_sealed_in_the_store() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(3).await;
    fixture.router.set_access(access);
    let metadata = fixture.open().await.unwrap();
    let key = metadata.object.as_ref().unwrap().key.clone();
    assert_eq!(key.len(), 32);

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let (cache_key, stored, sealed): (String, Vec<u8>, Vec<u8>) = connection
        .query_row(
            "SELECT cache_key, metadata, key_sealed FROM attachment_objects",
            [],
            |row| Ok((row.get(0)?, row.get(1)?, row.get(2)?)),
        )
        .unwrap();
    assert!(!contains_bytes(&stored, &key));
    assert!(!contains_bytes(&sealed, &key));
    assert_ne!(sealed, key);
    let opened =
        crate::transport::attachment_object::open_key(&fixture.identity, &cache_key, &sealed)
            .unwrap();
    assert_eq!(opened.to_vec(), key);

    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        3
    );
}

#[tokio::test]
async fn expired_attachment_object_is_ignored_and_replaced() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(6).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.unwrap().key;

    // Expire the row deterministically instead of sleeping for the real TTL.
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    fixture
        .router
        .set_attachment_cache_expiry(&authority, &cache_key, 0);

    let second = fixture.open().await.unwrap();
    let second_key = second.object.unwrap().key;
    assert_ne!(second_key, first_key, "expired object must be re-uploaded");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        6
    );

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the expired row is deleted before replacement");
}

#[tokio::test]
async fn a_second_device_never_reuses_the_first_devices_cached_object() {
    let fixture = attachment_fixture().await;
    // The fake enforces exactly what real Access enforces: an object belongs to
    // the reserving device and every other device gets 403.
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    // Device A materializes its own object.
    let first = fixture.open().await.unwrap();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let first_key = first.object.as_ref().unwrap().key.clone();

    // Device B is a different grant scope with its own fresh sealed handle for
    // the same native occurrence.
    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&session), None)
        .unwrap();
    let handle = fixture
        .router
        .seal_attachment(&scope, &fixture_native(Some(5)));
    assert_ne!(handle, fixture.handle, "device B mints its own handle");

    let metadata = open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &handle)
        .await
        .unwrap();
    let second_object = metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(
        second_object, first_object,
        "device B must own a distinct Access object"
    );
    assert_ne!(
        metadata.object.as_ref().unwrap().key,
        first_key,
        "device B re-encrypts its own object"
    );
    assert_eq!(
        metadata.attachment_ref, handle,
        "B's reference is restamped"
    );
    assert_eq!(
        metadata.session.as_ref().unwrap().session_id,
        fixture.session_id
    );
    // Each device performed its own native open and closed exactly once.
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 2);

    let captured = requests.lock().unwrap();
    assert_eq!(
        captured.len(),
        6,
        "device B reserves, uploads and finishes its own object"
    );
    assert_eq!(reserve_requests(&captured), 2, "one reserve per device");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        0,
        "both opens were misses; no cross-device cache hit verified"
    );
    assert_eq!(
        decrypt_like_core(&metadata, request_body_bytes(&captured[4])),
        b"hello"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_instance_is_unchecked() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    fixture
        .hub
        .set_checked(&fixture.instance, false)
        .expect("uncheck");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            code,
            whalerein_proto::ErrorCode::Forbidden | whalerein_proto::ErrorCode::Conflict
        ),
        "an unchecked instance rejects the cached object: {code:?}"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "the rejected cache hit must not touch the adapter"
    );
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_session_is_deactivated() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    fixture
        .hub
        .store()
        .deactivate_sessions(&authority, &fixture.instance)
        .expect("delete sessions");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "a deleted session must not reopen a native handle"
    );
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_the_session_becomes_stale() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    fixture
        .hub
        .store()
        .mark_sessions_stale(&authority, &fixture.instance)
        .expect("stale");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_survives_an_unavailable_instance_until_recovery() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // The agent process vanished between heartbeats: the live adapter handle is
    // gone while the instance and its sessions stay stored and non-stale.
    fixture.hub.forget_live_instances_for_test();
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InstanceUnavailable);

    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a transient outage must not evict the durable cache row"
    );
    assert_eq!(rows[0].object_id, first_object);
    {
        let captured = requests.lock().unwrap();
        assert_eq!(
            delete_requests(&captured),
            0,
            "no Access object may be released for a transient outage"
        );
        assert!(
            fence_requests(&captured).is_empty(),
            "a transient outage must not fence the conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 1);
    }

    // The agent reconnects under the same registration and incarnation.
    fixture
        .hub
        .attach_candidate(
            "synthetic",
            &fixture.adapter.candidate("reg-a").expect("candidate"),
        )
        .await
        .expect("recover");
    let recovered = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &recovered,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "the recovered open is a cache hit, not a new reserve"
    );
    assert_eq!(delete_requests(&captured), 0);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_survives_a_stale_session_until_recovery() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();

    // An inventory page that did not name this session marks it stale without
    // deleting it. The cached object is still authorized.
    fixture
        .hub
        .store()
        .mark_sessions_stale(&authority, &fixture.instance)
        .expect("stale");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Conflict);

    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(
        rows.len(),
        1,
        "a stale session must not evict the durable cache row"
    );
    {
        let captured = requests.lock().unwrap();
        assert_eq!(delete_requests(&captured), 0);
        assert!(
            fence_requests(&captured).is_empty(),
            "a stale session must not fence the conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 1);
    }

    // A complete inventory page names the session again and clears staleness.
    fixture
        .hub
        .refresh_inventory(&fixture.instance)
        .await
        .expect("refresh inventory");
    let recovered = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &recovered,
    )
    .await
    .unwrap();
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "the recovered open is a cache hit, not a new reserve"
    );
    assert_eq!(delete_requests(&captured), 0);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn revoking_device_a_keeps_device_bs_cached_object_reusable() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    // Device A materializes its own object.
    let a_metadata = fixture.open().await.unwrap();
    let a_object = a_metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();

    // Device B is a second grant scope with its own object in the same
    // conversation.
    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&session), None)
        .unwrap();
    let b_handle = fixture
        .router
        .seal_attachment(&scope, &fixture_native(Some(5)));
    let b_metadata =
        open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &b_handle)
            .await
            .unwrap();
    let b_key = b_metadata.object.as_ref().unwrap().key.clone();
    let b_object = b_metadata
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(a_object, b_object);
    assert_eq!(reserve_requests(&requests.lock().unwrap()), 2);

    // Revoke A exactly like the owner revocation path: the grant dies first,
    // then A's objects are released.
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let grant = fixture
        .hub
        .store()
        .active_grant_for_device(&authority, fixture.device_id.as_str())
        .unwrap()
        .expect("device A grant");
    assert!(fixture
        .hub
        .revoke_grant(&grant.grant_id, "test revocation")
        .unwrap());
    let removed = fixture
        .router
        .delete_device_attachments(fixture.device_id.as_str())
        .await;
    assert_eq!(removed, 1);

    {
        let captured = requests.lock().unwrap();
        assert_eq!(
            delete_requests(&captured),
            1,
            "only the revoked device's Access object is released"
        );
        assert!(
            fence_requests(&captured).is_empty(),
            "device revocation must not fence the shared conversation scope"
        );
        assert_eq!(reserve_requests(&captured), 2);
    }

    // Only A's row is gone; B's object is untouched.
    let rows = fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap();
    assert_eq!(rows.len(), 1);
    assert_eq!(rows[0].device_id, tablet.as_str());
    assert_eq!(rows[0].object_id, b_object);

    // A is denied.
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    assert!(
        matches!(
            code,
            whalerein_proto::ErrorCode::Forbidden | whalerein_proto::ErrorCode::Internal
        ),
        "the revoked device is denied: {code:?}"
    );
    let a_handle = fixture.reseal(Some(5));
    assert!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &a_handle
        )
        .await
        .is_err(),
        "the revoked device stays denied even with a fresh handle"
    );

    // B still reads its cached object without a new reserve.
    let b_again =
        open_attachment_metadata(&fixture.router, &tablet, &fixture.session_id, &b_handle)
            .await
            .unwrap();
    assert_eq!(b_again.object.as_ref().unwrap().key, b_key);
    assert_eq!(
        b_again
            .object
            .as_ref()
            .unwrap()
            .object
            .as_ref()
            .unwrap()
            .object_id,
        b_object
    );
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        2,
        "device B reuses its own cached object"
    );
    assert_eq!(delete_requests(&captured), 1);
    assert!(fence_requests(&captured).is_empty());
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_cached_attachment_is_rejected_after_shared_store_consent_is_revoked() {
    let fixture = attachment_fixture_with_store(
        crate::StoreKind::Shared {
            store_id: "store-1".into(),
            opt_in: false,
        },
        false,
        Some("store-1"),
        true,
        "text/plain",
    )
    .await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    assert_eq!(first.size, 5);

    fixture
        .hub
        .set_store_consent("store-1", false)
        .expect("revoke consent");
    let fresh = fixture.reseal(Some(5));
    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Forbidden);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "the cached object must not be served after consent is withdrawn"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(
        delete_requests(&captured),
        1,
        "the cached object is released"
    );
    assert_eq!(
        fence_requests(&captured).len(),
        1,
        "lost consent fences the conversation scope"
    );
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn attachment_metrics_track_hits_misses_verify_and_flights() {
    let fixture = attachment_fixture().await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let fresh = fixture.reseal(Some(5));
    open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    let text = fixture.router.metrics_snapshot();
    assert!(
        text.contains("whalerein_hub_attachment_cache_hits_total 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_cache_misses_total 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_verify_total{result=\"found\"} 1"),
        "{text}"
    );
    assert!(
        text.contains("whalerein_hub_attachment_flights 0"),
        "{text}"
    );
    server.abort();
}

#[tokio::test]
async fn repeated_cache_hits_do_not_reverify_within_the_positive_ttl() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    for _ in 0..3 {
        let fresh = fixture.reseal(Some(5));
        let metadata = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fresh,
        )
        .await
        .unwrap();
        assert_eq!(metadata.object.as_ref().unwrap().key, first_key);
    }
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        1,
        "only the first open uploads"
    );
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "repeated cache hits reuse one verify result inside the TTL"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_negative_verify_result_is_not_retried_immediately() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(404).await;
    fixture.router.set_access(access);
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    // Two device-scoped rows name the same dead Access object. The first open
    // caches the 404 negatively; the second must not hit Access verify again.
    let object_id = "0123456789abcdef0123456789abcdef";
    for device in ["phone", "tablet"] {
        let native = fixture_native(Some(5));
        let key = super::attachment_cache_key(
            &fixture.router.host_id,
            &authority,
            &fixture.instance,
            &fixture.session_id,
            device,
            &native,
            5,
        );
        fixture.router.persist_attachment_object(
            &authority,
            &key,
            device,
            &fixture.session_id,
            &cached_attachment_metadata_with_object(
                &session,
                object_id,
                now + 10 * 60 * 1000,
                now + 10 * 60 * 1000,
            ),
            &[7u8; 32],
            now + 10 * 60 * 1000,
        );
    }

    let tablet = DeviceId::parse("tablet").unwrap();
    fixture
        .hub
        .admit_cloud_device(
            &tablet,
            crate::PublicKeyRef::from_public_key(b"tablet"),
            Rights::FULL,
        )
        .unwrap();
    let tablet_session = crate::PublicSessionId::from_hex(&fixture.session_id).unwrap();
    let tablet_scope = fixture
        .router
        .attachment_scope(tablet.as_str(), Some(&tablet_session), None)
        .unwrap();
    let tablet_handle = fixture
        .router
        .seal_attachment(&tablet_scope, &fixture_native(Some(5)));

    let first = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fixture.reseal(Some(5)),
    )
    .await
    .unwrap();
    assert!(first.object.is_some());
    let second = open_attachment_metadata(
        &fixture.router,
        &tablet,
        &fixture.session_id,
        &tablet_handle,
    )
    .await
    .unwrap();
    assert!(second.object.is_some());
    let captured = requests.lock().unwrap();
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "a fresh negative result suppresses the immediate second verify"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn a_stale_verify_cannot_delete_a_newer_cache_row() {
    let fixture = attachment_fixture().await;
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let key = super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &fixture.instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &fixture_native(Some(5)),
        5,
    );
    let old_object = "aaaaaaaaaaaaaaaaaaaaaaaaaaaaaaaa";
    let new_object = "bbbbbbbbbbbbbbbbbbbbbbbbbbbbbbbb";
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata_with_object(
            &session,
            old_object,
            now + 10 * 60 * 1000,
            now + 10 * 60 * 1000,
        ),
        &[1u8; 32],
        now + 10 * 60 * 1000,
    );
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata_with_object(
            &session,
            new_object,
            now + 10 * 60 * 1000,
            now + 10 * 60 * 1000,
        ),
        &[2u8; 32],
        now + 10 * 60 * 1000,
    );

    assert!(
        !fixture
            .router
            .invalidate_attachment_cache_at(&authority, &key, Some(old_object)),
        "a stale generation must not match a newer row"
    );
    let row = fixture
        .hub
        .store()
        .attachment_object(&authority, &key, now)
        .unwrap()
        .expect("the fresh row survives");
    assert_eq!(row.object_id, new_object);
    assert!(fixture
        .router
        .invalidate_attachment_cache_at(&authority, &key, Some(new_object)));
    assert!(fixture
        .hub
        .store()
        .attachment_object(&authority, &key, now)
        .unwrap()
        .is_none());
}

#[tokio::test]
async fn a_cache_row_inside_the_safety_margin_is_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    let now = crate::util::now_unix_ms();
    // Two minutes of lifetime is below the five-minute safety margin.
    fixture
        .router
        .set_attachment_cache_expiry(&authority, &cache_key, now + 2 * 60 * 1000);

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a nearly expired object is re-materialized instead of served"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn maintenance_purges_expired_cache_rows_with_an_injected_clock() {
    let fixture = attachment_fixture().await;
    let now = crate::util::now_unix_ms();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let key = super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &fixture.instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &fixture_native(Some(5)),
        5,
    );
    fixture.router.persist_attachment_object(
        &authority,
        &key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata(&session, now + 1_000, now + 1_000),
        &[3u8; 32],
        now + 1_000,
    );
    assert_eq!(
        fixture
            .hub
            .store()
            .count_attachment_objects(&authority, now)
            .unwrap(),
        1
    );
    fixture
        .router
        .run_attachment_maintenance_at(now + 2_000)
        .await;
    assert_eq!(
        fixture
            .hub
            .store()
            .count_attachment_objects(&authority, now + 2_000)
            .unwrap(),
        0,
        "periodic maintenance removes rows that expired without a lookup"
    );
}

#[tokio::test]
async fn media_types_are_normalized_before_upload_and_on_cache_hits() {
    for (source, expected) in [
        ("", "application/octet-stream"),
        ("image/png; charset=binary", "image/png"),
        ("  IMAGE/PNG  ", "image/png"),
        ("image/照片", "application/octet-stream"),
    ] {
        let fixture = attachment_fixture_with_media(source).await;
        let (access, _requests, server) = serve_owned_attachment_access(204).await;
        fixture.router.set_access(access);
        let first = fixture.open().await.unwrap();
        assert_eq!(first.media_type, expected, "source {source:?}");
        let fresh = fixture.reseal(Some(5));
        let second = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fresh,
        )
        .await
        .unwrap();
        assert_eq!(second.media_type, expected, "cache hit for {source:?}");
        server.abort();
    }
}

#[tokio::test]
async fn a_declared_size_mismatch_is_rejected_and_never_cached() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        Some(99),
        false,
    )
    .await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::PayloadDigestMismatch);
    assert!(detail.contains("size"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(
        reserve_requests(&captured),
        0,
        "a mismatch must not upload the object"
    );
    drop(captured);
    assert_eq!(
        open_attachments_in(&fixture),
        0,
        "the native handle is closed"
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0);
    server.abort();
}

#[tokio::test]
async fn an_unknown_declared_size_uses_the_actual_spooled_bytes() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        Some(0),
        false,
    )
    .await;
    let (access, _requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let metadata = fixture.open().await.unwrap();
    assert_eq!(metadata.size, 5);
    let object = metadata.object.as_ref().unwrap();
    assert_eq!(object.plaintext_bytes, 5);
    assert_eq!(object.plaintext_sha256.len(), 32);
    server.abort();
}

#[tokio::test]
async fn an_attachment_over_the_local_size_limit_is_rejected_before_spooling() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.router.set_attachment_max_bytes_for_test(4);
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::PayloadTooLarge);
    assert!(detail.contains("size limit"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 0);
    drop(captured);
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(
        rows, 0,
        "an over-limit attachment never creates a cache row"
    );
    server.abort();
}

#[tokio::test]
async fn an_oversized_sealed_reference_is_rejected_before_unsealing() {
    let fixture = attachment_fixture().await;
    let (code, detail) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: fixture.session_id.clone(),
                }),
                attachment_ref: "x".repeat(2049),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InvalidArgument);
    assert!(detail.contains("too large"), "{detail}");
}

#[tokio::test]
async fn a_tampered_object_id_cannot_reuse_the_cached_metadata() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute(
                "UPDATE attachment_objects SET object_id = 'ffffffffffffffffffffffffffffffff'",
                [],
            )
            .unwrap();
    }
    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a tampered row is evicted and re-materialized"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn attachment_reserve_carries_the_conversation_scope() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let captured = requests.lock().unwrap();
    let reserve = captured
        .iter()
        .find(|request| recorded_request_line(request) == "POST /v1/relay/objects HTTP/1.1")
        .expect("one reserve");
    let body: serde_json::Value = serde_json::from_slice(request_body_bytes(reserve)).unwrap();
    assert_eq!(
        body["attachmentScope"].as_str(),
        Some(fixture.session_id.as_str()),
        "Access fences attachment objects by conversation scope"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn deleting_a_session_releases_objects_and_fences_the_scope() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let removed = fixture
        .router
        .delete_session_attachments(&fixture.session_id)
        .await;
    assert_eq!(removed, 1);
    let captured = requests.lock().unwrap();
    assert_eq!(delete_requests(&captured), 1);
    let fences = fence_requests(&captured);
    assert_eq!(fences.len(), 1);
    let body: serde_json::Value = serde_json::from_slice(request_body_bytes(fences[0])).unwrap();
    assert_eq!(body["host_id"], "host-1");
    assert_eq!(body["scope"], fixture.session_id);
    assert!(body["signed_at_unix_ms"].as_i64().is_some());
    assert!(!body["signature"].as_str().unwrap().is_empty());
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn opening_an_unknown_session_fences_nothing() {
    const UNKNOWN_SESSION: &str = "deadbeefdeadbeefdeadbeefdeadbeef";
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    let (code, _) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        UNKNOWN_SESSION,
        &fixture.handle,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::NotFound);

    let captured = requests.lock().unwrap();
    assert!(
        fence_requests(&captured).is_empty(),
        "an unknown session has no object to protect, so it must never fence"
    );
    assert!(
        captured.is_empty(),
        "an unknown session open must not call Access at all"
    );
    drop(captured);

    // No fence row and no attachment row were left behind for the unknown id.
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, UNKNOWN_SESSION)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn repeated_unknown_session_opens_do_not_accumulate_fence_calls() {
    const UNKNOWN_SESSION: &str = "deadbeefdeadbeefdeadbeefdeadbeef";
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);

    for _ in 0..8 {
        let (code, _) = open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            UNKNOWN_SESSION,
            &fixture.handle,
        )
        .await
        .unwrap_err();
        assert_eq!(code, whalerein_proto::ErrorCode::NotFound);
    }

    let captured = requests.lock().unwrap();
    assert!(
        fence_requests(&captured).is_empty(),
        "repeated unknown-session opens must never accumulate Access fence rows"
    );
    assert!(
        captured.is_empty(),
        "repeated unknown-session opens must not emit any Access request"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn deleting_a_session_with_cached_rows_fences_once() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();

    assert_eq!(
        fixture
            .router
            .delete_session_attachments(&fixture.session_id)
            .await,
        1,
        "the cached row is removed before the fence"
    );
    assert_eq!(
        fixture
            .router
            .delete_session_attachments(&fixture.session_id)
            .await,
        0,
        "a repeat cleanup has no row left to remove"
    );

    let captured = requests.lock().unwrap();
    assert_eq!(
        fence_requests(&captured).len(),
        1,
        "a session that cached objects still fences exactly once"
    );
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    assert!(fixture
        .hub
        .store()
        .attachment_objects_for_session(&authority, &fixture.session_id)
        .unwrap()
        .is_empty());
    server.abort();
}

#[tokio::test]
async fn revoking_a_device_releases_its_objects() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(204).await;
    fixture.router.set_access(access);
    fixture.open().await.unwrap();
    let removed = fixture
        .router
        .delete_device_attachments(fixture.device_id.as_str())
        .await;
    assert_eq!(removed, 1);
    let captured = requests.lock().unwrap();
    assert_eq!(delete_requests(&captured), 1);
    assert!(
        fence_requests(&captured).is_empty(),
        "device revocation releases only its own objects; Access enforces the          device grant per object, so the shared scope stays valid for other devices"
    );
    drop(captured);
    server.abort();
}

#[tokio::test]
async fn invalidated_attachment_cache_is_reuploaded_on_the_next_open() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(6).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.unwrap().key;

    // The conservative self-heal seam: a caller that learned the object is gone
    // drops the row by cache key. The next open must materialize a new object.
    let (_authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    assert!(fixture.router.invalidate_attachment_cache(&cache_key));

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.unwrap().key,
        first_key,
        "an invalidated object is uploaded again"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        6
    );
}

#[tokio::test]
async fn a_verified_cache_hit_reuses_the_object_without_a_new_upload() {
    let fixture = attachment_fixture().await;
    let (access, reserves, verifies, _deletes, server) =
        serve_verifying_attachment_access(204).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(
        reserves.load(Ordering::SeqCst),
        1,
        "a verified cache hit must not reserve again"
    );
    assert_eq!(
        verifies.load(Ordering::SeqCst),
        1,
        "the cache hit verifies exactly once"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "byte metadata names the object before any native open"
    );
    server.abort();
}

#[tokio::test]
async fn a_missing_provider_object_is_evicted_deleted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(404).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_object = first
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    let second_object = second
        .object
        .as_ref()
        .unwrap()
        .object
        .as_ref()
        .unwrap()
        .object_id
        .clone();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a provider 404 must re-materialize the object"
    );
    assert_ne!(
        second_object, first_object,
        "the replacement names a new Access object"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2, "one replacement upload");
    assert_eq!(
        cache_hit_verify_requests(&captured),
        1,
        "only the cache hit verifies; the replacement upload does not"
    );
    assert_eq!(
        delete_requests(&captured),
        1,
        "the dead Access object is deleted before re-upload"
    );
    assert!(
        captured
            .iter()
            .filter(|request| recorded_request_line(request).starts_with("DELETE "))
            .all(|request| recorded_request_path(request).ends_with(&first_object)),
        "the delete names the old object id"
    );
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the dead row is deleted before replacement");
    server.abort();
}

#[tokio::test]
async fn a_digest_mismatch_is_deleted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(409).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "a 409 content mismatch must re-materialize the object"
    );
    let captured = requests.lock().unwrap();
    assert_eq!(reserve_requests(&captured), 2);
    assert_eq!(cache_hit_verify_requests(&captured), 1);
    assert_eq!(delete_requests(&captured), 1);
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    server.abort();
}

#[tokio::test]
async fn a_verify_server_error_fails_closed_without_serving_stale_metadata() {
    let fixture = attachment_fixture().await;
    let (access, requests, server) = serve_owned_attachment_access(500).await;
    fixture.router.set_access(access);
    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();

    let fresh = fixture.reseal(Some(5));
    let (code, detail) = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("verification"), "{detail}");
    let captured = requests.lock().unwrap();
    assert_eq!(
        cache_hit_verify_requests(&captured),
        3,
        "a 5xx is retried a bounded number of times"
    );
    assert_eq!(
        reserve_requests(&captured),
        1,
        "no re-upload on verify errors"
    );
    assert_eq!(delete_requests(&captured), 0);
    drop(captured);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the cache row survives a transient verify outage");
    // The cached key was never handed out again.
    assert!(!first_key.is_empty());
    server.abort();
}

#[tokio::test]
async fn invalidation_without_an_authority_is_a_noop() {
    let dir = tempfile::tempdir().unwrap();
    let hub = Hub::open(HubConfig::new(dir.path().join("hub"))).unwrap();
    let router = HostRouter::new(hub, "host-1", HostIdentity::generate());
    assert!(!router.invalidate_attachment_cache("attachment-cache-key"));
}

#[tokio::test]
async fn concurrent_attachment_opens_upload_once() {
    let fixture = attachment_fixture().await;
    let (access, counter, server) =
        serve_counting_attachment_access(Duration::from_millis(80)).await;
    fixture.router.set_access(access);
    let (first, second, third, fourth) = tokio::join!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &fixture.handle,
        ),
    );
    let keys: Vec<Vec<u8>> = [first, second, third, fourth]
        .into_iter()
        .map(|result| result.unwrap().object.unwrap().key)
        .collect();
    for key in &keys[1..] {
        assert_eq!(key, &keys[0], "waiters reuse the leader's object");
    }
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "one upload issues exactly reserve, put and ready"
    );
    server.abort();
}

#[tokio::test]
async fn attachment_open_without_object_transport_is_unavailable() {
    let fixture = attachment_fixture().await;
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("not configured"), "{detail}");
}

#[tokio::test]
async fn attachment_open_rejects_a_malformed_session_or_handle() {
    let fixture = attachment_fixture().await;
    let (code, _) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: "not-a-session".into(),
                }),
                attachment_ref: fixture.handle.clone(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::InvalidArgument);

    let (code, _) = fixture
        .router
        .attachment_open(
            &fixture.device_id,
            "channel",
            "trace-test",
            whalerein_proto::OpenAttachment {
                session: Some(whalerein_proto::SessionKey {
                    host_id: "host-1".into(),
                    session_id: fixture.session_id.clone(),
                }),
                attachment_ref: "not-a-handle".into(),
            },
        )
        .await
        .unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::NotFound);
}

#[tokio::test]
async fn an_undecryptable_cached_attachment_key_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);
    let first_key = fixture.open().await.unwrap().object.unwrap().key;
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute("UPDATE attachment_objects SET key_sealed = X'00'", [])
            .unwrap();
    }
    let second_key = fixture.open().await.unwrap().object.unwrap().key;
    assert_ne!(second_key, first_key, "a corrupt key must be re-sealed");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the corrupt row is deleted before replacement");
}

#[tokio::test]
async fn an_undecodable_cached_attachment_metadata_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);
    let first_key = fixture.open().await.unwrap().object.unwrap().key;
    {
        let connection = rusqlite::Connection::open(fixture.database()).unwrap();
        connection
            .execute("UPDATE attachment_objects SET metadata = X'00'", [])
            .unwrap();
    }
    let second_key = fixture.open().await.unwrap().object.unwrap().key;
    assert_ne!(
        second_key, first_key,
        "corrupt metadata must trigger a re-upload"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
}

#[tokio::test]
async fn a_rejected_attachment_upload_is_unavailable() {
    use tokio::io::{AsyncReadExt, AsyncWriteExt};

    let fixture = attachment_fixture().await;
    let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
    let address = listener.local_addr().unwrap();
    let server = tokio::spawn(async move {
        for _ in 0..2 {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 65536];
            let _ = stream.read(&mut buffer).await.unwrap();
            stream
                .write_all(
                    b"HTTP/1.1 500 Internal Server Error\r\ncontent-length: 0\r\nconnection: close\r\n\r\n",
                )
                .await
                .unwrap();
            stream.shutdown().await.unwrap();
        }
    });
    fixture
        .router
        .set_access(crate::transport::access::AccessClient::new(format!(
            "http://{address}"
        )));
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Unavailable);
    assert!(detail.contains("upload failed"), "{detail}");
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed upload closes the native handle exactly once"
    );
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed upload never persists a cache row");
    server.await.unwrap();
}

#[tokio::test]
async fn a_spool_write_failure_closes_the_native_handle_and_caches_nothing() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(0).await;
    fixture.router.set_access(access);
    fixture.router.fail_next_spool_writes();
    let (code, detail) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Internal);
    assert!(detail.contains("spool"), "{detail}");
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed spool closes the native handle exactly once"
    );
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed spool never persists a cache row");
    server.abort();
}

#[tokio::test]
async fn a_failed_pull_closes_the_native_handle_and_caches_nothing() {
    let fixture = attachment_fixture_full(
        crate::StoreKind::Isolated,
        true,
        None,
        false,
        "text/plain",
        None,
        true,
    )
    .await;
    let (access, server) = serve_fixed_attachment_access(0).await;
    fixture.router.set_access(access);
    let (code, _) = fixture.open().await.unwrap_err();
    assert_eq!(code, whalerein_proto::ErrorCode::Internal);
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "a failed pull closes the native handle exactly once"
    );
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 0, "a failed pull never persists a cache row");
    server.abort();
}

#[tokio::test]
async fn the_maintenance_reaper_closes_handles_that_outlive_the_ttl() {
    let fixture = attachment_fixture().await;
    let opened = fixture
        .hub
        .attachment_open(
            &fixture.device_id,
            &fixture.session_id,
            &fixture_native(None),
        )
        .await
        .unwrap();
    assert_eq!(open_attachments_in(&fixture), 1);
    fixture
        .router
        .run_attachment_maintenance_at(
            crate::util::now_unix_ms() + super::ATTACHMENT_OBJECT_TTL_MS + 1,
        )
        .await;
    assert_eq!(
        open_attachments_in(&fixture),
        0,
        "the reaper closes the row"
    );
    assert_eq!(
        fixture.adapter.attachment_close_count("reg-a"),
        1,
        "the reaper asks the adapter to close the leaked native reader"
    );
    let _ = opened;
}

fn cached_key(
    fixture: &AttachmentFixture,
    native: &crate::NativeAttachmentRef,
    size: u64,
) -> (String, String) {
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let instance = fixture
        .hub
        .session_instance(fixture.device_id.as_str(), &fixture.session_id)
        .unwrap();
    let key = super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        native,
        size,
    );
    (authority, key)
}

fn open_attachments_in(fixture: &AttachmentFixture) -> i64 {
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    connection
        .query_row(
            "SELECT COUNT(*) FROM attachments WHERE open = 1",
            [],
            |row| row.get(0),
        )
        .unwrap()
}

#[tokio::test]
async fn attachment_object_cache_and_handle_expire_on_the_same_ttl() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_recorded_attachment_access(3).await;
    fixture.router.set_access(access);

    // Exercise both the pre-flight lookup and the in-flight lookup for a
    // byte-bearing handle: this first open misses both and uploads.
    let handle = fixture.reseal(Some(5));
    let before = crate::util::now_unix_ms();
    let metadata = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &handle,
    )
    .await
    .unwrap();
    let after = crate::util::now_unix_ms();
    let ttl = super::ATTACHMENT_OBJECT_TTL_MS;
    let payload = metadata.object.as_ref().unwrap().object.as_ref().unwrap();
    assert_eq!(metadata.expires_at_unix_ms, payload.expires_at_unix_ms);
    assert!(metadata.expires_at_unix_ms >= before + ttl);
    assert!(metadata.expires_at_unix_ms <= after + ttl);
    assert!(
        metadata.expires_at_unix_ms > before + 300_000,
        "the hidden five-minute cap must be gone"
    );

    let requests = server.await.unwrap();
    assert_eq!(requests.len(), 3);
    let reserve: serde_json::Value = serde_json::from_str(request_body(&requests[0])).unwrap();
    assert_eq!(
        reserve["expiresAtUnixMs"].as_i64(),
        Some(metadata.expires_at_unix_ms)
    );

    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let row_expiry: i64 = connection
        .query_row("SELECT expires_at FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(row_expiry, metadata.expires_at_unix_ms);

    let handle_before = crate::util::now_unix_ms();
    let handle = fixture.reseal(None);
    let handle_after = crate::util::now_unix_ms();
    let handle_expiry =
        crate::transport::attachment_handle::expiry_for_test(&fixture.identity, &handle).unwrap();
    assert!(handle_expiry >= handle_before + ttl);
    assert!(handle_expiry <= handle_after + ttl);
}

#[tokio::test]
async fn a_fresh_sealed_reference_reuses_the_cached_object_and_closes_the_native_handle() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);

    // A fresh history read mints a different sealed handle for the same native
    // attachment. It must hit the durable object and close the handle it had to
    // open because the handle carried no byte count.
    let fresh = fixture.reseal(None);
    assert_ne!(fresh, fixture.handle);
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(
        second.attachment_ref, fresh,
        "the fresh reference is restamped"
    );
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 2);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 2);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4,
        "one upload and one verify only"
    );
}

#[tokio::test]
async fn a_cache_hit_with_byte_metadata_never_opens_a_native_handle() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(4).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 1);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);

    let fresh = fixture.reseal(Some(5));
    assert_ne!(fresh, fixture.handle);
    let second = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(second.attachment_ref, fresh);
    assert_eq!(second.object.as_ref().unwrap().key, first_key);
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "byte metadata names the object before any native open"
    );
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);
    assert_eq!(open_attachments_in(&fixture), 0, "no handle stays open");
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        4,
        "one upload and one verify only"
    );
}

#[tokio::test]
async fn an_unexpired_cached_object_survives_past_the_old_five_minute_cap() {
    let fixture = attachment_fixture().await;
    let authority = fixture
        .hub
        .authority()
        .expect("authority")
        .authority
        .as_str()
        .to_string();
    let instance = fixture
        .hub
        .session_instance(fixture.device_id.as_str(), &fixture.session_id)
        .unwrap();
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let native = fixture_native(Some(5));
    let cache_key = super::attachment_cache_key(
        &fixture.router.host_id,
        &authority,
        &instance,
        &fixture.session_id,
        fixture.device_id.as_str(),
        &native,
        5,
    );
    let now = crate::util::now_unix_ms();
    let expires_at = now + 10 * 60 * 1000;
    let key = [9u8; 32];
    fixture.router.persist_attachment_object(
        &authority,
        &cache_key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &cached_attachment_metadata(&session, expires_at, expires_at),
        &key,
        expires_at,
    );

    // No Access client is configured: only a cache hit can succeed.
    let fresh = fixture.reseal(Some(5));
    let metadata = open_attachment_metadata(
        &fixture.router,
        &fixture.device_id,
        &fixture.session_id,
        &fresh,
    )
    .await
    .unwrap();
    assert_eq!(metadata.attachment_ref, fresh);
    assert_eq!(metadata.expires_at_unix_ms, expires_at);
    assert_eq!(fixture.adapter.attachment_open_count("reg-a"), 0);
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 0);
}

#[tokio::test]
async fn an_expired_payload_reference_is_evicted_and_reuploaded() {
    let fixture = attachment_fixture().await;
    let (access, server) = serve_fixed_attachment_access(7).await;
    fixture.router.set_access(access);

    let first = fixture.open().await.unwrap();
    let first_key = first.object.as_ref().unwrap().key.clone();
    let (authority, cache_key) = cached_key(&fixture, &fixture_native(None), 5);
    let session = whalerein_proto::SessionKey {
        host_id: "host-1".into(),
        session_id: fixture.session_id.clone(),
    };
    let now = crate::util::now_unix_ms();
    // The row claims a long lifetime but the Access reference has expired.
    let metadata = cached_attachment_metadata(&session, now + 10 * 60 * 1000, now - 1);
    fixture.router.persist_attachment_object(
        &authority,
        &cache_key,
        fixture.device_id.as_str(),
        &fixture.session_id,
        &metadata,
        &[4u8; 32],
        now + 10 * 60 * 1000,
    );

    let second = fixture.open().await.unwrap();
    assert_ne!(
        second.object.as_ref().unwrap().key,
        first_key,
        "an expired payload reference must be re-uploaded"
    );
    assert_eq!(
        tokio::time::timeout(Duration::from_secs(5), server)
            .await
            .expect("access server finished")
            .unwrap(),
        7
    );
    let connection = rusqlite::Connection::open(fixture.database()).unwrap();
    let rows: i64 = connection
        .query_row("SELECT COUNT(*) FROM attachment_objects", [], |row| {
            row.get(0)
        })
        .unwrap();
    assert_eq!(rows, 1, "the expired reference row is replaced");
}

#[tokio::test]
async fn concurrent_opens_with_fresh_references_share_one_upload() {
    let fixture = attachment_fixture().await;
    let (access, counter, server) =
        serve_counting_attachment_access(Duration::from_millis(80)).await;
    fixture.router.set_access(access);
    let handles = [
        fixture.reseal(None),
        fixture.reseal(None),
        fixture.reseal(None),
        fixture.reseal(None),
    ];
    let (first, second, third, fourth) = tokio::join!(
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[0],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[1],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[2],
        ),
        open_attachment_metadata(
            &fixture.router,
            &fixture.device_id,
            &fixture.session_id,
            &handles[3],
        ),
    );
    let keys: Vec<Vec<u8>> = [first, second, third, fourth]
        .into_iter()
        .map(|result| result.unwrap().object.unwrap().key)
        .collect();
    for key in &keys[1..] {
        assert_eq!(key, &keys[0], "waiters reuse the leader's object");
    }
    assert_eq!(
        counter.load(Ordering::SeqCst),
        3,
        "one upload issues exactly reserve, put and ready"
    );
    assert_eq!(
        fixture.adapter.attachment_open_count("reg-a"),
        1,
        "one native open for every fresh handle"
    );
    assert_eq!(fixture.adapter.attachment_close_count("reg-a"), 1);
    server.abort();
}

#[test]
fn attachment_cache_key_is_stable_bounded_and_scope_sensitive() {
    let native = fixture_native(Some(5));
    let key = super::attachment_cache_key(
        "host",
        "authority",
        "instance",
        "session",
        "device",
        &native,
        99,
    );
    assert_eq!(key.len(), 64, "the cache key stays one bounded digest");
    assert_eq!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            99
        )
    );
    assert_eq!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            1234
        ),
        "native bytes win over the opened-size fallback"
    );

    let mut other = native.clone();
    other.attachment_id = "att-2".into();
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            99
        )
    );
    let mut other = native.clone();
    other.media_type = "image/png".into();
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            99
        )
    );
    let mut other = native.clone();
    other.bytes = Some(6);
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &other,
            5
        )
    );
    // Content-addressed Sources can reuse one native id and byte length while
    // presenting a different display name; the cache must not return the
    // first name for the second occurrence.
    let mut renamed = native.clone();
    renamed.name = Some("report.txt".into());
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &renamed,
            99
        )
    );
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "other",
            "session",
            "device",
            &native,
            99
        )
    );
    assert_ne!(
        key,
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "other",
            "device",
            &native,
            99
        )
    );
    assert_ne!(
        key,
        super::attachment_cache_key(
            "other",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            99
        )
    );

    let no_bytes = fixture_native(None);
    assert_eq!(
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &no_bytes,
            5
        ),
        super::attachment_cache_key(
            "host",
            "authority",
            "instance",
            "session",
            "device",
            &native,
            5
        ),
        "an opened-size fallback matches the equivalent byte-bearing identity"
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
        "installing a route is not a broker connection"
    );
    assert_eq!(metrics.cloud_state(), CloudState::Connecting);
    // The MQTT transport calls this only after a CONNACK.
    router.note_cloud_ready();
    assert!(metrics.cloud_last_ready_unix_ms().is_some());
    assert_eq!(metrics.cloud_state(), CloudState::Ready);
    metrics.mark_cloud_ready(1_700_000_000_000);
    router.reset_connection();
    router.reset_connection();
    assert_eq!(metrics.cloud_reconnects(), 2);
    // The real broker connection is followed by Access's authoritative final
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
async fn broker_disconnect_removes_pending_handshakes_and_only_its_client_channel() {
    let (_hub, router, mut device) = fixture().await;
    let connection = "0123456789abcdef:fixture-observer";
    device.begin(router.host_id());
    let hello = device.hello(router.host_id(), ROUTING_VERSION);
    let mut first = request("fixture-hello", RequestKind::Handshake, &device, hello);
    first.connection_ref = connection.into();
    let result = router.handle(first).await.unwrap();
    assert_eq!(
        result.status,
        whalerein_proto::OnlineStatus::Succeeded as i32
    );
    assert_eq!(router.pending.lock().unwrap().len(), 1);
    router.close_device_connection(PHONE, "");
    assert_eq!(router.pending.lock().unwrap().len(), 1);
    router.close_device_connection(PHONE, connection);
    assert!(router.pending.lock().unwrap().is_empty());

    device.channel_id = "later-channel".into();
    establish(&router, &mut device).await;
    assert_eq!(router.owner_snapshot(Default::default()).clients.len(), 1);
    router.close_device_connection(PHONE, connection);
    assert_eq!(router.owner_snapshot(Default::default()).clients.len(), 1);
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
        "a route without a CONNACK is not ready"
    );
    assert_eq!(snapshot.cloud.reconnects, 0);
    assert_eq!(
        snapshot.cloud.last_ready_unix_ms, None,
        "no CONNACK must not fabricate a ready timestamp"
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
    use ed25519_dalek::Signer as _;
    let now = crate::util::now_unix_ms();
    let mut authority = whalerein_proto::ScopedAuthority {
        auth_version: "whalerein/v1/scoped-authority-v1".into(),
        authority_id: "authority-1".into(),
        issuer: route.issuer.clone(),
        audience: route.audience.clone(),
        environment: route.environment.clone(),
        workspace_id: workspace.into(),
        host_id: "host-1".into(),
        device_id: PHONE.into(),
        session_id: session.into(),
        grant_generation: 2,
        host_grant_generation: 1,
        serving_node_id: route.node_id.clone(),
        route_generation: route.generation,
        session_proof_public_key: vec![3u8; 32],
        policy_revision: "r1".into(),
        issued_at_unix_ms: now,
        expires_at_unix_ms: now + 30_000,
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
