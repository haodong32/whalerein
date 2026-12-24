use chacha20poly1305::aead::{Aead, Payload};
use chacha20poly1305::{ChaCha20Poly1305, KeyInit};
use hkdf::Hkdf;
use ml_kem::kem::{Decapsulate, Encapsulate, KeyExport, TryKeyInit};
use ml_kem::ml_kem_768::{Ciphertext, DecapsulationKey, EncapsulationKey};
use sha2::{Digest, Sha256};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};
use zeroize::{Zeroize, ZeroizeOnDrop, Zeroizing};

use crate::{
    ChannelKeys, CryptoError, HeapSecret, HybridIdentity, HybridPublicKey, HybridSignature,
    HYBRID_PUBLIC_KEY_LEN, HYBRID_SIGNATURE_LEN,
};

const PROTOCOL: &[u8] = b"WhaleRein_SIGMA_I_X25519_MLKEM768_Ed25519_MLDSA65_ChaChaPoly_SHA256";
const EPHEMERAL_SALT: &[u8] = b"whalerein/v1/ephemeral";
const X25519_LEN: usize = 32;
const KEM_PUBLIC_LEN: usize = 1184;
const KEM_CIPHERTEXT_LEN: usize = 1088;
const MSG1_PREFIX_LEN: usize = X25519_LEN + KEM_PUBLIC_LEN;
const MSG2_PREFIX_LEN: usize = X25519_LEN + KEM_CIPHERTEXT_LEN;
const IDENTITY_HEADER_LEN: usize = HYBRID_PUBLIC_KEY_LEN + HYBRID_SIGNATURE_LEN;
const TAG_LEN: usize = 16;
const MAX_FRAME_LEN: usize = u16::MAX as usize;

pub fn pairing_prologue(host_id: &str, token_hash_hex: &str, claim_id: &str) -> String {
    format!("whalerein/v1/pairing|{host_id}|{token_hash_hex}|{claim_id}")
}

pub fn channel_prologue(host_id: &str, device_id: &str, channel_id: &str) -> String {
    format!("whalerein/v1/channel|{host_id}|{device_id}|{channel_id}")
}

pub fn self_status_prologue(host_id: &str, device_id: &str, grant_id: &str) -> String {
    format!("whalerein/v1/self-status|{host_id}|{device_id}|{grant_id}")
}

/// The sole ephemeral secret persisted by the pairing initiator for replay.
#[derive(ZeroizeOnDrop)]
pub struct EphemeralSeed([u8; 32]);

impl std::fmt::Debug for EphemeralSeed {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.write_str("EphemeralSeed(..)")
    }
}

impl TryFrom<&[u8]> for EphemeralSeed {
    type Error = CryptoError;

    fn try_from(bytes: &[u8]) -> Result<Self, Self::Error> {
        Ok(Self(bytes.try_into().map_err(|_| CryptoError::InvalidKey)?))
    }
}

impl EphemeralSeed {
    pub fn generate() -> Result<Self, CryptoError> {
        let mut result = Self([0; 32]);
        getrandom::fill(&mut result.0).map_err(|_| CryptoError::Randomness)?;
        Ok(result)
    }

    pub fn as_bytes(&self) -> &[u8; 32] {
        &self.0
    }

    fn key_pair(&self) -> (X25519Secret, HeapSecret<DecapsulationKey>) {
        let hkdf = Hkdf::<Sha256>::new(Some(EPHEMERAL_SALT), &self.0);
        let x25519 = X25519Secret::from(*expand::<32>(&hkdf, b"whalerein/v1/ephemeral/x25519"));
        let kem_seed =
            Zeroizing::new((*expand::<64>(&hkdf, b"whalerein/v1/ephemeral/mlkem768")).into());
        (
            x25519,
            HeapSecret::new(DecapsulationKey::from_seed(*kem_seed)),
        )
    }
}

struct Transcript([u8; 32]);

impl Transcript {
    fn new(prologue: &str) -> Result<Self, CryptoError> {
        let mut transcript = Self(Sha256::digest(PROTOCOL).into());
        transcript.mix(prologue.as_bytes())?;
        Ok(transcript)
    }

    fn mix(&mut self, data: &[u8]) -> Result<(), CryptoError> {
        let mut hash = Sha256::new();
        hash.update(self.0);
        hash.update(length_bytes(data)?);
        hash.update(data);
        self.0 = hash.finalize().into();
        Ok(())
    }
}

#[derive(ZeroizeOnDrop)]
struct KeySchedule {
    prk: Zeroizing<[u8; 32]>,
    initiator_key: Zeroizing<[u8; 32]>,
}

impl KeySchedule {
    fn new(
        transcript: &Transcript,
        dh: &x25519_dalek::SharedSecret,
        kem: &ml_kem::SharedKey,
    ) -> (Self, Zeroizing<[u8; 32]>) {
        let mut input = Zeroizing::new([0; 64]);
        input[..32].copy_from_slice(dh.as_bytes());
        input[32..].copy_from_slice(kem);
        let (mut extracted, hkdf) = Hkdf::<Sha256>::extract(Some(&transcript.0), &input[..]);
        let mut prk = Zeroizing::new([0; 32]);
        prk.copy_from_slice(&extracted);
        extracted.as_mut_slice().zeroize();
        let responder_key = expand(&hkdf, b"whalerein/v1/hs/r2i");
        let initiator_key = expand(&hkdf, b"whalerein/v1/hs/i2r");
        (Self { prk, initiator_key }, responder_key)
    }

    fn split(&self, transcript: &Transcript) -> ChannelKeys {
        let hkdf = Hkdf::<Sha256>::from_prk(&self.prk[..]).expect("PRK has SHA-256 output length");
        let mut info = b"whalerein/v1/split".to_vec();
        info.extend_from_slice(&transcript.0);
        let keys = expand::<64>(&hkdf, &info);
        ChannelKeys::from_expanded(&keys)
    }
}

/// Device state after sending Msg 1. Drop discards both ephemeral private keys.
pub struct Initiator {
    transcript: Transcript,
    x25519: X25519Secret,
    kem: HeapSecret<DecapsulationKey>,
}

impl ZeroizeOnDrop for Initiator {}

impl Initiator {
    pub fn start(
        prologue: &str,
        payload: &[u8],
        seed: &EphemeralSeed,
    ) -> Result<(Self, Vec<u8>), CryptoError> {
        check_payload(payload, MSG1_PREFIX_LEN)?;
        let (x25519, kem) = seed.key_pair();
        let public = X25519Public::from(&x25519);
        let kem_public = kem.encapsulation_key().to_bytes();
        let mut transcript = Transcript::new(prologue)?;
        transcript.mix(public.as_bytes())?;
        transcript.mix(&kem_public)?;
        transcript.mix(payload)?;
        let mut message = Vec::with_capacity(MSG1_PREFIX_LEN + payload.len());
        message.extend_from_slice(public.as_bytes());
        message.extend_from_slice(&kem_public);
        message.extend_from_slice(payload);
        Ok((
            Self {
                transcript,
                x25519,
                kem,
            },
            message,
        ))
    }

    /// Authenticate the responder before exposing its identity or reply payload.
    pub fn receive(self, message: &[u8]) -> Result<AuthenticatedResponder, CryptoError> {
        check_frame(message, MSG2_PREFIX_LEN + IDENTITY_HEADER_LEN + TAG_LEN)?;
        let (public, rest) = message.split_at(X25519_LEN);
        let (kem_ciphertext, encrypted) = rest.split_at(KEM_CIPHERTEXT_LEN);
        let kem_ciphertext =
            Ciphertext::try_from(kem_ciphertext).map_err(|_| CryptoError::InvalidHandshake)?;
        let Self {
            mut transcript,
            x25519,
            kem,
        } = self;
        transcript.mix(public)?;
        transcript.mix(&kem_ciphertext)?;
        let (keys, responder_key) = {
            let dh = checked_dh(&x25519, public)?;
            let shared_kem = Zeroizing::new(kem.decapsulate(&kem_ciphertext));
            KeySchedule::new(&transcript, &dh, &shared_kem)
        };
        drop((x25519, kem));
        let plaintext = open(&responder_key, &transcript, encrypted)?;
        drop(responder_key);
        let (peer, payload) =
            verify_payload(b"whalerein/v1/sig/responder", &transcript, &plaintext)?;
        transcript.mix(encrypted)?;
        Ok(AuthenticatedResponder {
            transcript,
            keys,
            peer,
            payload: Zeroizing::new(payload.to_vec()),
        })
    }
}

/// Msg 2 verified with both keys. The caller must check the trusted pin before
/// sealing Msg 3, including when accepting a new pairing interactively.
#[derive(ZeroizeOnDrop)]
pub struct AuthenticatedResponder {
    #[zeroize(skip)]
    transcript: Transcript,
    keys: KeySchedule,
    #[zeroize(skip)]
    peer: HybridPublicKey,
    payload: Zeroizing<Vec<u8>>,
}

impl AuthenticatedResponder {
    pub fn peer(&self) -> &HybridPublicKey {
        &self.peer
    }

    pub fn payload(&self) -> &[u8] {
        &self.payload
    }

    /// Transcript hash after msg 1 and msg 2 and before msg 3 (`h_msg2`).
    ///
    /// This is the pre-finish binding for the App-session proof carried inside
    /// the encrypted, device-signed msg 3. Signing the proof over this hash
    /// keeps msg 3 AEAD-encrypted and identity-signed while also binding the
    /// proof to the exact `msg1 || msg2` transcript: a recorded msg 3, with
    /// its embedded proof, cannot be replayed into another handshake because
    /// the responder recomputes the same hash from its own transcript and the
    /// signature check fails as soon as any earlier byte differs.
    ///
    /// It is deliberately distinct from [`EstablishedHandshake::handshake_hash`]
    /// (`h_final`), which additionally mixes msg 3 and remains the sole input
    /// for the traffic-key split. The responder exposes the identical value
    /// through [`Responder::pre_finish_transcript_hash`] and returns it on
    /// [`EstablishedHandshake::pre_finish_handshake_hash`].
    pub fn pre_finish_transcript_hash(&self) -> [u8; 32] {
        self.transcript.0
    }

    pub fn finish(
        mut self,
        pinned_fingerprint: &str,
        identity: &HybridIdentity,
        payload: &[u8],
    ) -> Result<(EstablishedHandshake, Vec<u8>), CryptoError> {
        if !self
            .peer
            .fingerprint()
            .eq_ignore_ascii_case(pinned_fingerprint)
        {
            return Err(CryptoError::FingerprintMismatch);
        }
        check_payload(payload, IDENTITY_HEADER_LEN + TAG_LEN)?;
        let pre_finish_handshake_hash = self.transcript.0;
        let signed = authenticated_payload(
            b"whalerein/v1/sig/initiator",
            &self.transcript,
            identity,
            payload,
        )?;
        let message = seal(&self.keys.initiator_key, &self.transcript, &signed)?;
        self.transcript.mix(&message)?;
        Ok((
            EstablishedHandshake {
                keys: self.keys.split(&self.transcript),
                peer: self.peer.clone(),
                handshake_hash: self.transcript.0,
                pre_finish_handshake_hash,
            },
            message,
        ))
    }
}

/// Parsed and transcript-bound Msg 1. The host may check admission using its
/// public payload before generating Msg 2.
pub struct IncomingHello<'a> {
    transcript: Transcript,
    public: &'a [u8],
    kem: Box<EncapsulationKey>,
    payload: &'a [u8],
}

impl<'a> IncomingHello<'a> {
    pub fn parse(prologue: &str, message: &'a [u8]) -> Result<Self, CryptoError> {
        check_frame(message, MSG1_PREFIX_LEN)?;
        let (public, rest) = message.split_at(X25519_LEN);
        let (kem_bytes, payload) = rest.split_at(KEM_PUBLIC_LEN);
        let mut transcript = Transcript::new(prologue)?;
        transcript.mix(public)?;
        transcript.mix(kem_bytes)?;
        transcript.mix(payload)?;
        let kem = Box::new(
            EncapsulationKey::new_from_slice(kem_bytes)
                .map_err(|_| CryptoError::InvalidHandshake)?,
        );
        Ok(Self {
            transcript,
            public,
            kem,
            payload,
        })
    }

    pub fn payload(&self) -> &'a [u8] {
        self.payload
    }

    pub fn respond(
        self,
        identity: &HybridIdentity,
        payload: &[u8],
    ) -> Result<(Responder, Vec<u8>), CryptoError> {
        self.respond_with(
            X25519Secret::from(*random()?),
            identity,
            payload,
            Encapsulate::encapsulate,
        )
    }

    fn respond_with(
        self,
        secret: X25519Secret,
        identity: &HybridIdentity,
        payload: &[u8],
        encapsulate: impl FnOnce(&EncapsulationKey) -> (Ciphertext, ml_kem::SharedKey),
    ) -> Result<(Responder, Vec<u8>), CryptoError> {
        check_payload(payload, MSG2_PREFIX_LEN + IDENTITY_HEADER_LEN + TAG_LEN)?;
        let mut transcript = self.transcript;
        let public = X25519Public::from(&secret);
        let dh = checked_dh(&secret, self.public)?;
        let (ciphertext, kem) = encapsulate(&self.kem);
        let kem = Zeroizing::new(kem);
        transcript.mix(public.as_bytes())?;
        transcript.mix(&ciphertext)?;
        let (keys, responder_key) = KeySchedule::new(&transcript, &dh, &kem);
        drop((secret, dh, kem));
        let signed = authenticated_payload(
            b"whalerein/v1/sig/responder",
            &transcript,
            identity,
            payload,
        )?;
        let encrypted = seal(&responder_key, &transcript, &signed)?;
        transcript.mix(&encrypted)?;
        let mut message = Vec::with_capacity(MSG2_PREFIX_LEN + encrypted.len());
        message.extend_from_slice(public.as_bytes());
        message.extend_from_slice(&ciphertext);
        message.extend_from_slice(&encrypted);
        Ok((Responder { transcript, keys }, message))
    }
}

/// Host state after sending Msg 2.
#[derive(ZeroizeOnDrop)]
pub struct Responder {
    #[zeroize(skip)]
    transcript: Transcript,
    keys: KeySchedule,
}

impl Responder {
    /// Transcript hash after msg 1 and msg 2 and before msg 3 (`h_msg2`).
    ///
    /// The responder can hand the pending channel's pre-finish binding to its
    /// admission layer before calling [`Responder::finish`]. It must match
    /// [`AuthenticatedResponder::pre_finish_transcript_hash`] for the same
    /// handshake and is distinct from the post-finish
    /// [`EstablishedHandshake::handshake_hash`].
    pub fn pre_finish_transcript_hash(&self) -> [u8; 32] {
        self.transcript.0
    }

    pub fn finish(
        mut self,
        message: &[u8],
    ) -> Result<(EstablishedHandshake, Zeroizing<Vec<u8>>), CryptoError> {
        check_frame(message, IDENTITY_HEADER_LEN + TAG_LEN)?;
        let pre_finish_handshake_hash = self.transcript.0;
        let plaintext = open(&self.keys.initiator_key, &self.transcript, message)?;
        let (peer, payload) =
            verify_payload(b"whalerein/v1/sig/initiator", &self.transcript, &plaintext)?;
        self.transcript.mix(message)?;
        Ok((
            EstablishedHandshake {
                keys: self.keys.split(&self.transcript),
                peer,
                handshake_hash: self.transcript.0,
                pre_finish_handshake_hash,
            },
            Zeroizing::new(payload.to_vec()),
        ))
    }
}

pub struct EstablishedHandshake {
    pub keys: ChannelKeys,
    pub peer: HybridPublicKey,
    /// `h_final`: transcript hash after msg 3. It is the public channel binding
    /// and the only transcript input to the traffic-key split.
    pub handshake_hash: [u8; 32],
    /// `h_msg2`: transcript hash after msg 2 and before msg 3. It is the
    /// binding a `SessionProof` carried in msg 3 signs over (`msg1 || msg2`),
    /// so it must never be confused with `handshake_hash`. The initiator sees
    /// the identical value through
    /// [`AuthenticatedResponder::pre_finish_transcript_hash`] before sealing
    /// msg 3, and the responder through
    /// [`Responder::pre_finish_transcript_hash`] before verifying it.
    pub pre_finish_handshake_hash: [u8; 32],
}

impl ZeroizeOnDrop for EstablishedHandshake {}

fn checked_dh(
    secret: &X25519Secret,
    peer: &[u8],
) -> Result<x25519_dalek::SharedSecret, CryptoError> {
    let public = X25519Public::from(<[u8; 32]>::try_from(peer).expect("fixed X25519 key length"));
    let shared = secret.diffie_hellman(&public);
    if !shared.was_contributory() {
        return Err(CryptoError::Authentication);
    }
    Ok(shared)
}

fn expand<const N: usize>(hkdf: &Hkdf<Sha256>, info: &[u8]) -> Zeroizing<[u8; N]> {
    let mut result = Zeroizing::new([0; N]);
    hkdf.expand(info, &mut result[..])
        .expect("bounded HKDF output");
    result
}

fn random() -> Result<Zeroizing<[u8; 32]>, CryptoError> {
    let mut bytes = Zeroizing::new([0; 32]);
    getrandom::fill(&mut *bytes).map_err(|_| CryptoError::Randomness)?;
    Ok(bytes)
}

fn length_bytes(data: &[u8]) -> Result<[u8; 4], CryptoError> {
    Ok(u32::try_from(data.len())
        .map_err(|_| CryptoError::InvalidHandshake)?
        .to_be_bytes())
}

fn check_payload(payload: &[u8], overhead: usize) -> Result<(), CryptoError> {
    if payload.len() > MAX_FRAME_LEN - overhead {
        return Err(CryptoError::InvalidHandshake);
    }
    Ok(())
}

fn check_frame(message: &[u8], min: usize) -> Result<(), CryptoError> {
    if !(min..=MAX_FRAME_LEN).contains(&message.len()) {
        return Err(CryptoError::InvalidHandshake);
    }
    Ok(())
}

fn signature_input(
    domain: &[u8],
    transcript: &Transcript,
    key: &HybridPublicKey,
    payload: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let mut input = Zeroizing::new(Vec::with_capacity(
        domain.len() + 32 + HYBRID_PUBLIC_KEY_LEN + 4 + payload.len(),
    ));
    input.extend_from_slice(domain);
    input.extend_from_slice(&transcript.0);
    input.extend_from_slice(key.as_bytes());
    input.extend_from_slice(&length_bytes(payload)?);
    input.extend_from_slice(payload);
    Ok(input)
}

fn authenticated_payload(
    domain: &[u8],
    transcript: &Transcript,
    identity: &HybridIdentity,
    payload: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    let key = identity.public_key();
    let signature = identity.sign(&signature_input(domain, transcript, &key, payload)?);
    let mut output = Zeroizing::new(Vec::with_capacity(IDENTITY_HEADER_LEN + payload.len()));
    output.extend_from_slice(key.as_bytes());
    output.extend_from_slice(signature.as_bytes());
    output.extend_from_slice(payload);
    Ok(output)
}

fn verify_payload<'a>(
    domain: &[u8],
    transcript: &Transcript,
    plaintext: &'a [u8],
) -> Result<(HybridPublicKey, &'a [u8]), CryptoError> {
    check_frame(plaintext, IDENTITY_HEADER_LEN)?;
    let key = HybridPublicKey::try_from(&plaintext[..HYBRID_PUBLIC_KEY_LEN])?;
    let signature =
        HybridSignature::try_from(&plaintext[HYBRID_PUBLIC_KEY_LEN..IDENTITY_HEADER_LEN])?;
    let payload = &plaintext[IDENTITY_HEADER_LEN..];
    key.verify(
        &signature_input(domain, transcript, &key, payload)?,
        &signature,
    )?;
    Ok((key, payload))
}

fn seal(key: &[u8; 32], transcript: &Transcript, message: &[u8]) -> Result<Vec<u8>, CryptoError> {
    ChaCha20Poly1305::new(key.into())
        .encrypt(
            &[0; 12].into(),
            Payload {
                msg: message,
                aad: &transcript.0,
            },
        )
        .map_err(|_| CryptoError::Authentication)
}

fn open(
    key: &[u8; 32],
    transcript: &Transcript,
    message: &[u8],
) -> Result<Zeroizing<Vec<u8>>, CryptoError> {
    ChaCha20Poly1305::new(key.into())
        .decrypt(
            &[0; 12].into(),
            Payload {
                msg: message,
                aad: &transcript.0,
            },
        )
        .map(Zeroizing::new)
        .map_err(|_| CryptoError::Authentication)
}

#[cfg(any(test, feature = "protocol-testing"))]
pub(crate) mod vectors {
    use super::*;
    use crate::{ChannelRole, IdentitySeed, SecureChannel};
    use serde_json::json;

    const PAYLOAD1: &[u8] = b"AC-04.hello";
    const PAYLOAD2: &[u8] = b"AC-04.ready";
    const PAYLOAD3: &[u8] = b"AC-04.finish";

    fn identity(value: u8) -> HybridIdentity {
        IdentitySeed::try_from([value; 32].as_slice())
            .unwrap()
            .signing_identity()
    }

    fn start(prologue: &str) -> (Initiator, Vec<u8>) {
        let seed = EphemeralSeed::try_from([3; 32].as_slice()).unwrap();
        Initiator::start(prologue, PAYLOAD1, &seed).unwrap()
    }

    fn respond(prologue: &str, message: &[u8], host: &HybridIdentity) -> (Responder, Vec<u8>) {
        let hello = IncomingHello::parse(prologue, message).unwrap();
        assert_eq!(hello.payload(), PAYLOAD1);
        hello
            .respond_with(X25519Secret::from([4; 32]), host, PAYLOAD2, |key| {
                key.encapsulate_deterministic(&[5; 32].into())
            })
            .unwrap()
    }

    fn compute_vectors() -> serde_json::Value {
        let prologue = channel_prologue("fixture-host", "fixture-device", "fixture-channel");
        let host = identity(1);
        let device = identity(2);
        let fingerprint = host.public_key().fingerprint();
        let (initiator, msg1) = start(&prologue);
        let (responder, msg2) = respond(&prologue, &msg1, &host);
        let host_pre_finish = responder.pre_finish_transcript_hash();
        let authenticated = initiator.receive(&msg2).unwrap();
        assert_eq!(authenticated.payload(), PAYLOAD2);
        assert_eq!(authenticated.peer().fingerprint(), fingerprint);
        let client_pre_finish = authenticated.pre_finish_transcript_hash();
        assert_eq!(client_pre_finish, host_pre_finish);
        let (device_session, msg3) = authenticated
            .finish(&fingerprint, &device, PAYLOAD3)
            .unwrap();
        let (host_session, finish_payload) = responder.finish(&msg3).unwrap();
        assert_eq!(&*finish_payload, PAYLOAD3);
        assert_eq!(device_session.handshake_hash, host_session.handshake_hash);
        assert_eq!(
            device_session.pre_finish_handshake_hash,
            host_session.pre_finish_handshake_hash
        );
        assert_eq!(device_session.pre_finish_handshake_hash, client_pre_finish);
        assert_ne!(
            device_session.pre_finish_handshake_hash,
            device_session.handshake_hash
        );
        assert!(device_session.keys.c2h == host_session.keys.c2h);
        assert!(device_session.keys.h2c == host_session.keys.h2c);
        assert!(device_session.keys.c2h != device_session.keys.h2c);
        assert_eq!(host_session.peer, device.public_key());
        assert!(msg1.len() <= 4096);
        assert!(msg2.len() <= 12288);
        assert!(msg3.len() <= 12288);

        let aad = crate::request_aad(&crate::RequestAad {
            request_id: "fixture-request",
            host_id: "fixture-host",
            device_id: "fixture-device",
            kind: whalerein_proto::RequestKind::Query,
            command_id: "",
            expires_at_unix_ms: 50,
        });
        let device_channel = SecureChannel::new(
            ChannelRole::Device,
            "fixture-channel".into(),
            device_session.keys,
        );
        let host_channel = SecureChannel::new(
            ChannelRole::Host,
            "fixture-channel".into(),
            host_session.keys,
        );
        let frame = device_channel.seal(&aad, b"AC-09").unwrap();
        assert_eq!(host_channel.open(&aad, &frame).unwrap(), b"AC-09");
        let reply = host_channel.seal(&aad, b"AC-09").unwrap();
        assert_eq!(device_channel.open(&aad, &reply).unwrap(), b"AC-09");
        let event_aad = crate::event_aad(&crate::EventAad {
            host_id: "fixture-host",
            device_id: "fixture-device",
            channel_id: "fixture-channel",
            created_at_unix_ms: 60,
        });
        let event = host_channel.seal(&event_aad, b"AC-09").unwrap();
        assert_eq!(device_channel.open(&event_aad, &event).unwrap(), b"AC-09");

        let proof = b"whalerein/v1/host-auth|fixture";
        let signature = host.sign(proof);
        let fixture_seed = IdentitySeed::try_from([1; 32].as_slice()).unwrap();
        json!({
            "suite": "whalerein/v1",
            "host_fixture_seed_byte": 1,
            "device_fixture_seed_byte": 2,
            "initiator_fixture_seed_byte": 3,
            "responder_fixture_x25519_byte": 4,
            "encapsulation_fixture_random_byte": 5,
            "prologue": prologue,
            "host_fingerprint": fingerprint,
            "ed25519_public_key": hex::encode(host.public_key().ed25519()),
            "ml_dsa65_public_key": hex::encode(host.public_key().ml_dsa65()),
            "local_seal_key_sha256": hex::encode(Sha256::digest(fixture_seed.local_seal_key().as_bytes())),
            "control_proof": std::str::from_utf8(proof).unwrap(),
            "ed25519_signature": hex::encode(signature.ed25519()),
            "ml_dsa65_signature": hex::encode(signature.ml_dsa65()),
            "msg1_sha256": hex::encode(Sha256::digest(&msg1)),
            "msg2_sha256": hex::encode(Sha256::digest(&msg2)),
            "msg3_sha256": hex::encode(Sha256::digest(&msg3)),
            "msg1": hex::encode(&msg1),
            "msg2": hex::encode(&msg2),
            "msg3": hex::encode(&msg3),
            "msg_sizes": [msg1.len(), msg2.len(), msg3.len()],
            "handshake_hash": hex::encode(device_session.handshake_hash),
            "pre_finish_handshake_hash": hex::encode(device_session.pre_finish_handshake_hash),
            "request_aad": std::str::from_utf8(&aad).unwrap(),
            "nonce": hex::encode(&frame.nonce),
            "request_ciphertext": hex::encode(&frame.ciphertext),
            "response_ciphertext": hex::encode(&reply.ciphertext),
            "event_aad": std::str::from_utf8(&event_aad).unwrap(),
            "event_nonce": hex::encode(&event.nonce),
            "event_ciphertext": hex::encode(&event.ciphertext),
        })
    }

    #[cfg(feature = "protocol-testing")]
    pub fn verify(input: &str) -> Result<bool, serde_json::Error> {
        serde_json::from_str::<serde_json::Value>(input)
            .map(|expected| compute_vectors() == expected)
    }

    #[test]
    fn golden_vectors() {
        let vectors = compute_vectors();
        let path = std::path::Path::new(env!("CARGO_MANIFEST_DIR"))
            .join("../../proto/v1/pq_v1_vectors.json");
        if std::env::var_os("WHALE_REIN_UPDATE_VECTORS").is_some() {
            std::fs::write(
                &path,
                format!("{}\n", serde_json::to_string_pretty(&vectors).unwrap()),
            )
            .unwrap();
        }
        let expected: serde_json::Value =
            serde_json::from_str(&std::fs::read_to_string(path).unwrap()).unwrap();
        assert!(vectors == expected, "v1 fixture changed");
    }

    #[test]
    fn rejects_wrong_pin_and_tampered_transcript_or_ciphertext() {
        let prologue = pairing_prologue("fixture-host", "fixture-token-hash", "fixture-claim");
        let host = identity(1);
        let device = identity(2);
        let (initiator, msg1) = start(&prologue);
        assert_eq!(msg1, start(&prologue).1);
        let (_, msg2) = respond(&prologue, &msg1, &host);
        let authenticated = initiator.receive(&msg2).unwrap();
        assert!(matches!(
            authenticated.finish("bad-pin", &device, PAYLOAD3),
            Err(CryptoError::FingerprintMismatch)
        ));
        let (wrong_prologue, _) = start(&self_status_prologue(
            "fixture-host",
            "fixture-device",
            "fixture-grant",
        ));
        assert!(wrong_prologue.receive(&msg2).is_err());

        for offset in [0, X25519_LEN, MSG2_PREFIX_LEN, msg2.len() - 1] {
            let mut modified = msg2.clone();
            modified[offset] ^= 1;
            assert!(start(&prologue).0.receive(&modified).is_err());
        }

        let mut modified_hello = msg1.clone();
        modified_hello[X25519_LEN] ^= 1;
        if let Ok(hello) = IncomingHello::parse(&prologue, &modified_hello) {
            let (_, altered_msg2) = hello.respond(&host, PAYLOAD2).unwrap();
            assert!(start(&prologue).0.receive(&altered_msg2).is_err());
        }

        let (responder, msg2) = respond(&prologue, &msg1, &host);
        let (_, mut msg3) = start(&prologue)
            .0
            .receive(&msg2)
            .unwrap()
            .finish(&host.public_key().fingerprint(), &device, PAYLOAD3)
            .unwrap();
        msg3.push(0);
        assert!(responder.finish(&msg3).is_err());
    }

    #[test]
    fn role_labels_and_prologues_are_purpose_separated() {
        // A signature made for one purpose must not verify for another: the
        // role label, the pre-ciphertext transcript hash and the prologue are
        // all part of the signed bytes.
        let host = identity(1);
        let prologue = channel_prologue("h", "d", "c");
        let mut transcript = Transcript::new(&prologue).unwrap();
        transcript.mix(b"fixture").unwrap();
        let responder_signed =
            authenticated_payload(b"whalerein/v1/sig/responder", &transcript, &host, PAYLOAD2)
                .unwrap();
        assert!(verify_payload(
            b"whalerein/v1/sig/responder",
            &transcript,
            &responder_signed
        )
        .is_ok());
        assert_eq!(
            verify_payload(
                b"whalerein/v1/sig/initiator",
                &transcript,
                &responder_signed
            ),
            Err(CryptoError::Authentication),
            "a responder-purpose signature verified as an initiator signature"
        );

        // A different transcript (another channel, another handshake type) must
        // not accept the same signature.
        let mut other_channel = Transcript::new(&channel_prologue("h", "d", "other")).unwrap();
        other_channel.mix(b"fixture").unwrap();
        assert_eq!(
            verify_payload(
                b"whalerein/v1/sig/responder",
                &other_channel,
                &responder_signed
            ),
            Err(CryptoError::Authentication)
        );
        let mut pairing = Transcript::new(&pairing_prologue("h", "token-hash", "claim")).unwrap();
        pairing.mix(b"fixture").unwrap();
        assert_eq!(
            verify_payload(b"whalerein/v1/sig/responder", &pairing, &responder_signed),
            Err(CryptoError::Authentication),
            "a channel-purpose signature verified inside a pairing transcript"
        );

        // The three handshake purposes start with distinct prologue labels, so
        // even identical identifier fields cannot alias them.
        let channel = channel_prologue("h", "d", "c");
        let pairing_same_fields = pairing_prologue("h", "d", "c");
        let self_status_same_fields = self_status_prologue("h", "d", "c");
        assert_ne!(channel, pairing_same_fields);
        assert_ne!(channel, self_status_same_fields);
        assert_ne!(pairing_same_fields, self_status_same_fields);
    }

    #[test]
    fn handshakes_from_other_purposes_cannot_be_replayed() {
        // A recorded Msg 2 for one handshake type cannot enter another: the
        // prologue is mixed into the transcript, so the AEAD AAD differs.
        let host = identity(1);
        let pairing = pairing_prologue("fixture-host", "token-hash", "claim");
        let channel = channel_prologue("fixture-host", "fixture-device", "fixture-channel");
        let (pairing_initiator, msg1) = start(&pairing);
        let (_, msg2) = respond(&pairing, &msg1, &host);
        assert!(pairing_initiator.receive(&msg2).is_ok());
        let (channel_initiator, _) = start(&channel);
        assert!(
            channel_initiator.receive(&msg2).is_err(),
            "pairing Msg 2 was accepted in a channel handshake"
        );
    }

    #[test]
    fn authenticated_payload_rejects_modified_identity_signatures_and_body() {
        let host = identity(1);
        let transcript =
            Transcript::new("whalerein/v1/channel|fixture-host|fixture-device|fixture").unwrap();
        let domain = b"whalerein/v1/sig/responder";
        let authenticated = authenticated_payload(domain, &transcript, &host, PAYLOAD2).unwrap();
        for offset in [
            0,
            32,
            HYBRID_PUBLIC_KEY_LEN,
            HYBRID_PUBLIC_KEY_LEN + 64,
            IDENTITY_HEADER_LEN,
        ] {
            let mut modified = Zeroizing::new(authenticated.to_vec());
            modified[offset] ^= 1;
            assert!(verify_payload(domain, &transcript, &modified).is_err());
        }
    }

    #[test]
    fn both_agreement_secrets_and_transcript_bind_the_traffic_keys() {
        let local = X25519Secret::from([3; 32]);
        let first_peer = X25519Public::from(&X25519Secret::from([5; 32]));
        let second_peer = X25519Public::from(&X25519Secret::from([6; 32]));
        let dh = checked_dh(&local, first_peer.as_bytes()).unwrap();
        let changed_dh = checked_dh(&local, second_peer.as_bytes()).unwrap();
        let kem = Zeroizing::new([7; 32].into());
        let changed_kem = Zeroizing::new([8; 32].into());
        let first =
            Transcript::new("whalerein/v1/channel|fixture-host|fixture-device|first").unwrap();
        let mut changed_transcript = Transcript(first.0);
        changed_transcript
            .mix(b"modified KEM transcript fixture")
            .unwrap();
        let baseline = KeySchedule::new(&first, &dh, &kem).0.split(&first);
        let channel = SecureChannel::new(ChannelRole::Device, "fixture".into(), baseline);
        let frame = channel.seal(b"fixture-aad", b"fixture").unwrap();
        for altered in [
            KeySchedule::new(&first, &changed_dh, &kem).0.split(&first),
            KeySchedule::new(&first, &dh, &changed_kem).0.split(&first),
            KeySchedule::new(&changed_transcript, &dh, &kem)
                .0
                .split(&first),
            KeySchedule::new(&first, &dh, &kem)
                .0
                .split(&changed_transcript),
        ] {
            let receiver = SecureChannel::new(ChannelRole::Host, "fixture".into(), altered);
            assert!(receiver.open(b"fixture-aad", &frame).is_err());
        }
    }

    #[test]
    fn rejects_low_order_and_out_of_bounds_frames() {
        let prologue = channel_prologue("h", "d", "c");
        let host = identity(1);
        let (_, mut msg1) = start(&prologue);
        msg1[..X25519_LEN].fill(0);
        let hello = IncomingHello::parse(&prologue, &msg1).unwrap();
        assert!(matches!(
            hello.respond(&host, PAYLOAD2),
            Err(CryptoError::Authentication)
        ));
        let oversized = vec![0; MAX_FRAME_LEN + 1];
        let limit = vec![0; MAX_FRAME_LEN - MSG1_PREFIX_LEN];
        let seed = EphemeralSeed::generate().unwrap();
        assert!(EphemeralSeed::try_from([0; 31].as_slice()).is_err());
        assert_eq!(format!("{seed:?}"), "EphemeralSeed(..)");
        assert!(Initiator::start(&prologue, &oversized, &seed).is_err());
        assert_eq!(
            Initiator::start(&prologue, &limit, &seed).unwrap().1.len(),
            MAX_FRAME_LEN
        );

        for message in [&[0; 1][..], &oversized[..]] {
            assert!(IncomingHello::parse(&prologue, message).is_err());
            let (initiator, msg1) = start(&prologue);
            assert!(initiator.receive(message).is_err());
            let (responder, _) = respond(&prologue, &msg1, &host);
            assert!(responder.finish(message).is_err());
        }
    }

    #[test]
    fn pre_finish_hash_agrees_and_differs_from_the_final_hash() {
        let prologue = channel_prologue("h", "d", "c");
        let host = identity(1);
        let device = identity(2);
        let pin = host.public_key().fingerprint();
        let (initiator, msg1) = start(&prologue);
        let (responder, msg2) = respond(&prologue, &msg1, &host);
        let host_pre_finish = responder.pre_finish_transcript_hash();
        let authenticated = initiator.receive(&msg2).unwrap();
        let client_pre_finish = authenticated.pre_finish_transcript_hash();
        assert_eq!(client_pre_finish, host_pre_finish);

        let (client_session, msg3) = authenticated.finish(&pin, &device, PAYLOAD3).unwrap();
        let (host_session, _) = responder.finish(&msg3).unwrap();
        assert_eq!(client_session.pre_finish_handshake_hash, client_pre_finish);
        assert_eq!(host_session.pre_finish_handshake_hash, host_pre_finish);
        assert_eq!(client_session.handshake_hash, host_session.handshake_hash);
        assert_ne!(
            client_session.pre_finish_handshake_hash,
            client_session.handshake_hash
        );

        // The pre-finish binding covers msg1 and msg2 only: the same
        // deterministic handshake yields the same value regardless of what
        // Msg 3 payload is sealed, while the final hash follows the ciphertext.
        let (other_initiator, other_msg1) = start(&prologue);
        let (other_responder, other_msg2) = respond(&prologue, &other_msg1, &host);
        assert_eq!(other_msg2, msg2);
        let other_authenticated = other_initiator.receive(&other_msg2).unwrap();
        assert_eq!(
            other_authenticated.pre_finish_transcript_hash(),
            client_pre_finish
        );
        let (other_session, other_msg3) = other_authenticated
            .finish(&pin, &device, b"AC-04.other")
            .unwrap();
        assert_eq!(other_session.pre_finish_handshake_hash, client_pre_finish);
        assert_ne!(other_session.handshake_hash, client_session.handshake_hash);
        let (other_host_session, _) = other_responder.finish(&other_msg3).unwrap();
        assert_eq!(
            other_host_session.pre_finish_handshake_hash,
            host_pre_finish
        );
    }

    #[test]
    fn finish_accepts_uppercase_pinned_fingerprint() {
        let prologue = channel_prologue("h", "d", "c");
        let host = identity(1);
        let device = identity(2);
        let (initiator, msg1) = start(&prologue);
        let (responder, msg2) = respond(&prologue, &msg1, &host);
        let authenticated = initiator.receive(&msg2).unwrap();
        let uppercase_pin = host.public_key().fingerprint().to_ascii_uppercase();
        let (client_established, msg3) = authenticated
            .finish(&uppercase_pin, &device, PAYLOAD3)
            .unwrap();
        let (host_established, received_payload) = responder.finish(&msg3).unwrap();
        assert_eq!(received_payload.as_slice(), PAYLOAD3);
        assert_eq!(
            client_established.handshake_hash,
            host_established.handshake_hash
        );
        assert_eq!(
            client_established.pre_finish_handshake_hash,
            host_established.pre_finish_handshake_hash
        );
    }
}
