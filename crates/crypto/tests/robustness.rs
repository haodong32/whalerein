//! Independent robustness checks for the cryptographic boundary.
//!
//! These tests deliberately avoid mirroring the implementation: critical values
//! are re-derived from the documented labels, key order and wire layout
//! (`proto/v1/WIRE.md`, `docs/security.md`) with the raw primitives, and
//! attacker-shaped inputs are pushed through the public API to prove the
//! boundary rejects them without panicking.

use ed25519_dalek::{Signature as EdSignature, VerifyingKey as EdKey};
use hkdf::Hkdf;
use sha2::{Digest, Sha256};
use whalerein_crypto::{
    channel_prologue, event_aad, request_aad, EphemeralSeed, EventAad, HybridIdentity,
    HybridPublicKey, HybridSignature, IdentitySeed, IncomingHello, Initiator, RequestAad,
    Responder, HYBRID_PUBLIC_KEY_LEN, HYBRID_SIGNATURE_LEN,
};
use x25519_dalek::{PublicKey as X25519Public, StaticSecret as X25519Secret};

/// Deterministic identities, matching the protocol fixture style.
fn identity(seed_byte: u8) -> HybridIdentity {
    IdentitySeed::try_from([seed_byte; 32].as_slice())
        .expect("32-byte seed")
        .signing_identity()
}

fn prologue() -> &'static str {
    "whalerein/v1/channel|fixture-host|fixture-device|fixture-channel"
}

fn start(prologue: &str) -> (Initiator, Vec<u8>) {
    let seed = EphemeralSeed::try_from([3; 32].as_slice()).expect("32-byte ephemeral seed");
    Initiator::start(prologue, b"AC-04.hello", &seed).expect("msg1")
}

fn respond(prologue: &str, message: &[u8], host: &HybridIdentity) -> (Responder, Vec<u8>) {
    let hello = IncomingHello::parse(prologue, message).expect("msg1 parses");
    hello.respond(host, b"AC-04.ready").expect("msg2")
}

fn fixture() -> serde_json::Value {
    serde_json::from_str(include_str!("../../../proto/v1/pq_v1_vectors.json"))
        .expect("fixture JSON")
}

fn hex_field(fixture: &serde_json::Value, name: &str) -> Vec<u8> {
    hex::decode(fixture[name].as_str().expect("string field")).expect("hex field")
}

fn xorshift(state: &mut u64) -> u64 {
    let mut value = *state;
    value ^= value << 13;
    value ^= value >> 7;
    value ^= value << 17;
    *state = value;
    value
}

fn pseudo_random(len: usize, seed: u64) -> Vec<u8> {
    let mut state = seed | 1;
    (0..len)
        .map(|_| (xorshift(&mut state) & 0xff) as u8)
        .collect()
}

/// Key and signature types accept exactly one fixed length and nothing else.
#[test]
fn fixed_key_and_signature_lengths_are_enforced() {
    for len in [
        0,
        1,
        31,
        32,
        HYBRID_PUBLIC_KEY_LEN - 1,
        HYBRID_PUBLIC_KEY_LEN,
        HYBRID_PUBLIC_KEY_LEN + 1,
    ] {
        let bytes = pseudo_random(len, 0x5eed);
        assert_eq!(
            HybridPublicKey::try_from(bytes.as_slice()).is_ok(),
            len == HYBRID_PUBLIC_KEY_LEN,
            "hybrid public key length {len}"
        );
    }
    for len in [
        0,
        1,
        63,
        64,
        HYBRID_SIGNATURE_LEN - 1,
        HYBRID_SIGNATURE_LEN,
        HYBRID_SIGNATURE_LEN + 1,
    ] {
        let bytes = pseudo_random(len, 0x5eed);
        assert_eq!(
            HybridSignature::try_from(bytes.as_slice()).is_ok(),
            len == HYBRID_SIGNATURE_LEN,
            "hybrid signature length {len}"
        );
    }
    for len in [0, 1, 31, 32, 33, 64] {
        let bytes = pseudo_random(len, 0x5eed);
        assert_eq!(
            IdentitySeed::try_from(bytes.as_slice()).is_ok(),
            len == 32,
            "identity seed length {len}"
        );
        assert_eq!(
            EphemeralSeed::try_from(bytes.as_slice()).is_ok(),
            len == 32,
            "ephemeral seed length {len}"
        );
    }
}

/// Structurally valid but attacker-chosen keys/signatures never verify and
/// never panic, including all-zero and all-ones halves in both positions.
#[test]
fn malformed_hybrid_keys_and_signatures_fail_verification_without_panic() {
    let host = identity(1);
    let signature = host.sign(b"payload");
    let key = host.public_key();

    let mut patterns: Vec<Vec<u8>> = vec![
        vec![0x00; HYBRID_PUBLIC_KEY_LEN],
        vec![0xff; HYBRID_PUBLIC_KEY_LEN],
        vec![0x01; HYBRID_PUBLIC_KEY_LEN],
        pseudo_random(HYBRID_PUBLIC_KEY_LEN, 0x1234),
        pseudo_random(HYBRID_PUBLIC_KEY_LEN, 0xabcd),
    ];
    // Valid Ed25519 half with a hostile ML-DSA half, and vice versa.
    let mut zero_pq = key.as_bytes().to_vec();
    zero_pq[32..].fill(0);
    patterns.push(zero_pq);
    let mut ones_ed = key.as_bytes().to_vec();
    ones_ed[..32].fill(0xff);
    patterns.push(ones_ed);
    // The eight canonical low-order Ed25519 encodings, all rejected by strict
    // verification, with the peer's valid ML-DSA half.
    for encoding in [
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc05",
        "c7176a703d4dd84fba3c0b760d10670f2a2053fa2c39ccc64ec7fd7792ac037a",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "26e8958fc2b227b045c3f489f2ef98f0d5dfac05d3c63339b13802886d53fc85",
    ] {
        let mut bytes = key.as_bytes().to_vec();
        bytes[..32].copy_from_slice(&hex::decode(encoding).expect("hex"));
        patterns.push(bytes);
    }
    assert!(
        patterns
            .iter()
            .all(|bytes| HybridPublicKey::try_from(bytes.as_slice()).is_ok()),
        "all these are length-valid keys"
    );
    for bytes in &patterns {
        let hostile = HybridPublicKey::try_from(bytes.as_slice()).expect("length-valid key");
        assert!(
            hostile.verify(b"payload", &signature).is_err(),
            "hostile hybrid key verified a real signature"
        );
        // The hostile key must also not be accepted by the raw pin comparison
        // path: its fingerprint cannot equal the real key's fingerprint.
        assert_ne!(hostile.fingerprint(), key.fingerprint());
    }

    for pattern in [0x00u8, 0xff, 0x01] {
        let hostile_signature =
            HybridSignature::try_from(vec![pattern; HYBRID_SIGNATURE_LEN].as_slice())
                .expect("length-valid signature");
        assert!(
            key.verify(b"payload", &hostile_signature).is_err(),
            "signature filled with {pattern:#04x} verified"
        );
    }
    for seed in [0u64, 1, 2, 3] {
        let random_signature =
            HybridSignature::try_from(pseudo_random(HYBRID_SIGNATURE_LEN, seed).as_slice())
                .expect("length-valid signature");
        assert!(key.verify(b"payload", &random_signature).is_err());
    }
}

/// Every handshake frame position rejects truncated and oversized inputs, and
/// random payloads never panic the message parsers.
#[test]
fn malformed_handshake_frames_are_rejected_without_panic() {
    // Documented v1 layout sizes (proto/v1/WIRE.md): 32-byte X25519 public key,
    // 1,184-byte ML-KEM-768 encapsulation key, then the payload.
    const MSG1_PREFIX: usize = 32 + 1_184;
    const MSG2_PREFIX: usize = 32 + 1_088;
    const IDENTITY_HEADER: usize = HYBRID_PUBLIC_KEY_LEN + HYBRID_SIGNATURE_LEN;
    const MSG3_MIN: usize = IDENTITY_HEADER + 16;
    const MAX_FRAME: usize = u16::MAX as usize;
    let host = identity(1);

    for len in [
        0,
        1,
        31,
        MSG1_PREFIX - 1,
        MSG1_PREFIX,
        MSG1_PREFIX + 1,
        MAX_FRAME + 1,
    ] {
        let frame = pseudo_random(len.min(MAX_FRAME + 16), 0x1111);
        if let Ok(hello) = IncomingHello::parse(prologue(), &frame) {
            // A length-valid random hello is a legitimate (if unknown) peer;
            // the host must handle it without panicking either way.
            let _ = hello.respond(&host, b"AC-04.ready");
        }
    }
    for len in [0, 1, MSG2_PREFIX, MSG2_PREFIX + 1, MAX_FRAME + 1] {
        let frame = pseudo_random(len.min(MAX_FRAME + 16), 0x2222);
        let (initiator, _) = start(prologue());
        assert!(initiator.receive(&frame).is_err(), "msg2 of {len} bytes");
    }
    for len in [
        0,
        1,
        16,
        MSG3_MIN - 1,
        MSG3_MIN,
        MSG3_MIN + 1,
        MAX_FRAME + 1,
    ] {
        let frame = pseudo_random(len.min(MAX_FRAME + 16), 0x3333);
        let (_, msg1) = start(prologue());
        let (responder, _) = respond(prologue(), &msg1, &host);
        assert!(responder.finish(&frame).is_err(), "msg3 of {len} bytes");
    }
    // A well-formed-sized handshake still works: the sweep above did not prove
    // rejection by accident.
    let (initiator, msg1) = start(prologue());
    let (responder, msg2) = respond(prologue(), &msg1, &host);
    let pin = host.public_key().fingerprint();
    let device = identity(2);
    let authenticated = initiator.receive(&msg2).expect("msg2 authenticates");
    let (_, msg3) = authenticated
        .finish(&pin, &device, b"AC-04.finish")
        .expect("msg3");
    assert!(responder.finish(&msg3).is_ok());
}

/// Non-contributory (low-order) X25519 peer keys fail the handshake instead of
/// producing a usable key schedule.
#[test]
fn low_order_x25519_peer_keys_are_rejected_by_the_handshake() {
    // Canonical low-order u-coordinate encodings, plus the all-zero identity.
    const CANDIDATES: &[&str] = &[
        "0000000000000000000000000000000000000000000000000000000000000000",
        "0100000000000000000000000000000000000000000000000000000000000000",
        "e0eb7a7c3b41b8ae1656e3faf19fc46ada098deb9c32b1fd866205165f49b800",
        "5f9c95bca3508c24b1d0b1559c83ef5b04445cc4581c8e86d8224eddd09f1157",
        "ecffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "edffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
        "eeffffffffffffffffffffffffffffffffffffffffffffffffffffffffffff7f",
    ];
    let host = identity(1);
    let probe = X25519Secret::from([7; 32]);
    let (_, honest_msg1) = start(prologue());
    let kem_public = &honest_msg1[32..];
    let mut low_order_seen = 0usize;
    for encoding in CANDIDATES {
        let bytes = hex::decode(encoding).expect("hex");
        let peer = X25519Public::from(<[u8; 32]>::try_from(bytes.as_slice()).expect("32 bytes"));
        if probe.diffie_hellman(&peer).was_contributory() {
            continue;
        }
        low_order_seen += 1;
        let mut msg1 = bytes;
        msg1.extend_from_slice(kem_public);
        msg1.extend_from_slice(b"AC-04.hello");
        let hello = IncomingHello::parse(prologue(), &msg1).expect("length-valid msg1");
        assert!(
            hello.respond(&host, b"AC-04.ready").is_err(),
            "low-order X25519 key {encoding} was accepted"
        );
    }
    assert!(
        low_order_seen >= 5,
        "low-order list covered {low_order_seen}"
    );
}

/// The fingerprint is SHA-256 over the documented label followed by the
/// Ed25519 public key and then the ML-DSA-65 public key, and key order matters.
#[test]
fn fingerprint_is_the_documented_label_over_both_keys_in_order() {
    let fixture = fixture();
    let ed = hex_field(&fixture, "ed25519_public_key");
    let pq = hex_field(&fixture, "ml_dsa65_public_key");
    let expected = fixture["host_fingerprint"].as_str().expect("fingerprint");

    let hybrid: Vec<u8> = ed.iter().chain(pq.iter()).copied().collect();
    assert_eq!(hybrid.len(), HYBRID_PUBLIC_KEY_LEN);
    let key = HybridPublicKey::try_from(hybrid.as_slice()).expect("fixture key");

    let mut hasher = Sha256::new();
    hasher.update(b"whalerein/fingerprint/v1");
    hasher.update(&ed);
    hasher.update(&pq);
    let derived = hex::encode(hasher.finalize());
    assert_eq!(derived, expected);
    assert_eq!(key.fingerprint(), expected);
    assert_eq!(derived.len(), 64);
    assert!(derived
        .bytes()
        .all(|byte| byte.is_ascii_digit() || (b'a'..=b'f').contains(&byte)));

    // The halves are not interchangeable.
    let mut reversed = Sha256::new();
    reversed.update(b"whalerein/fingerprint/v1");
    reversed.update(&pq);
    reversed.update(&ed);
    assert_ne!(hex::encode(reversed.finalize()), expected);
    assert_eq!(key.ed25519(), ed.as_slice());
    assert_eq!(key.ml_dsa65(), pq.as_slice());
}

/// Critical fixture values are re-derived independently of the crate's own
/// golden-vector computation: labels, HKDF info strings, signature inputs and
/// the epoch-check nonce layout.
#[test]
fn fixture_critical_values_match_independent_derivation() {
    let fixture = fixture();
    let ed = hex_field(&fixture, "ed25519_public_key");
    let control_proof = fixture["control_proof"].as_str().expect("proof");

    // The raw Ed25519 signature over the host-auth proof verifies with the
    // standard library verifier, not through the hybrid verify path.
    let ed_key = EdKey::from_bytes(<&[u8; 32]>::try_from(ed.as_slice()).expect("ed key"))
        .expect("valid ed key");
    let ed_signature =
        EdSignature::from_slice(&hex_field(&fixture, "ed25519_signature")).expect("ed signature");
    ed_key
        .verify_strict(control_proof.as_bytes(), &ed_signature)
        .expect("control proof signature");

    // Ephemeral X25519 public key from the documented HKDF derivation.
    let ephemeral_seed = bytes_seed(&fixture, "initiator_fixture_seed_byte");
    let hkdf = Hkdf::<Sha256>::new(Some(b"whalerein/v1/ephemeral"), &ephemeral_seed);
    let mut scalar = [0u8; 32];
    hkdf.expand(b"whalerein/v1/ephemeral/x25519", &mut scalar)
        .expect("32-byte expand");
    let derived_public = X25519Public::from(&X25519Secret::from(scalar));
    let msg1 = hex_field(&fixture, "msg1");
    assert_eq!(&msg1[..32], derived_public.as_bytes());
    assert_eq!(&msg1[1_216..], b"AC-04.hello", "msg1 payload");

    // Prologue and AAD byte layouts from WIRE.md.
    assert_eq!(
        channel_prologue("fixture-host", "fixture-device", "fixture-channel"),
        fixture["prologue"].as_str().expect("prologue")
    );
    let request_aad = request_aad(&RequestAad {
        request_id: "fixture-request",
        host_id: "fixture-host",
        device_id: "fixture-device",
        kind: whalerein_proto::RequestKind::Query,
        command_id: "",
        expires_at_unix_ms: 50,
    });
    assert_eq!(
        std::str::from_utf8(&request_aad).expect("utf8"),
        fixture["request_aad"].as_str().expect("request aad")
    );
    let event_aad = event_aad(&EventAad {
        host_id: "fixture-host",
        device_id: "fixture-device",
        channel_id: "fixture-channel",
        created_at_unix_ms: 60,
    });
    assert_eq!(
        std::str::from_utf8(&event_aad).expect("utf8"),
        fixture["event_aad"].as_str().expect("event aad")
    );

    // The suite epoch check: a fresh channel's first record uses counter 0, so
    // the nonce's leading four bytes are zero and the counter is big-endian.
    let nonce = hex::decode(fixture["nonce"].as_str().expect("nonce")).expect("hex");
    assert_eq!(nonce, whalerein_crypto::encode_nonce(0));
    let event_nonce = hex::decode(fixture["event_nonce"].as_str().expect("nonce")).expect("hex");
    assert_eq!(event_nonce, whalerein_crypto::encode_nonce(1));
    assert_eq!(
        whalerein_crypto::decode_nonce(&[0x01, 0, 0, 0, 0, 0, 0, 0, 0, 0, 0, 1]),
        Err(whalerein_crypto::CryptoError::InvalidNonce),
        "a retired random nonce must not decode as a counter"
    );

    // Message sizes from the documented field lengths.
    let sizes = fixture["msg_sizes"].as_array().expect("sizes");
    let msg1_len = sizes[0].as_u64().expect("size") as usize;
    let msg2_len = sizes[1].as_u64().expect("size") as usize;
    let msg3_len = sizes[2].as_u64().expect("size") as usize;
    assert_eq!(msg1_len, 32 + 1_184 + "AC-04.hello".len());
    assert_eq!(
        msg2_len,
        32 + 1_088 + HYBRID_PUBLIC_KEY_LEN + HYBRID_SIGNATURE_LEN + 16 + "AC-04.ready".len()
    );
    assert_eq!(
        msg3_len,
        HYBRID_PUBLIC_KEY_LEN + HYBRID_SIGNATURE_LEN + 16 + "AC-04.finish".len()
    );
}

fn bytes_seed(fixture: &serde_json::Value, field: &str) -> [u8; 32] {
    let byte = fixture[field].as_u64().expect("seed byte") as u8;
    [byte; 32]
}

/// The documented "strict Ed25519 verification" must reject the classic
/// non-canonical `S + L` malleation of an otherwise valid signature.
#[test]
fn non_canonical_ed25519_scalar_is_rejected() {
    // L = 2^252 + 27742317777372353535851937790883648493, little-endian.
    const ED25519_L: [u8; 32] = [
        0xed, 0xd3, 0xf5, 0x5c, 0x1a, 0x63, 0x12, 0x58, 0xd6, 0x9c, 0xf7, 0xa2, 0xde, 0xf9, 0x4d,
        0x14, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00, 0x00,
        0x00, 0x10,
    ];
    let identity = identity(7);
    let key = identity.public_key();
    let message = b"malleability";
    let signature = identity.sign(message);

    let mut s = [0u8; 32];
    s.copy_from_slice(&signature.ed25519()[32..]);
    let mut carry = 0u16;
    for index in 0..32 {
        let value = u16::from(s[index]) + u16::from(ED25519_L[index]) + carry;
        s[index] = value as u8;
        carry = value >> 8;
    }
    if carry != 0 {
        // S + L overflowed the 256-bit encoding; that is already not a valid
        // 32-byte scalar encoding and cannot be presented as one here.
        return;
    }
    let mut malleated = Vec::with_capacity(HYBRID_SIGNATURE_LEN);
    malleated.extend_from_slice(&signature.ed25519()[..32]);
    malleated.extend_from_slice(&s);
    malleated.extend_from_slice(signature.ml_dsa65());
    let malleated = HybridSignature::try_from(malleated.as_slice()).expect("length-valid");
    assert!(
        key.verify(message, &malleated).is_err(),
        "non-canonical Ed25519 S+L signature verified (malleable)"
    );
    // The untouched signature still verifies: the test rejected malformation,
    // not signature verification itself.
    key.verify(message, &signature).expect("original signature");
}

/// Secret-bearing types must print redacted Debug output only.
#[test]
fn debug_output_redacts_secret_material() {
    let seed = IdentitySeed::try_from([0x5a; 32].as_slice()).expect("seed");
    let identity = seed.signing_identity();
    let seal = seed.local_seal_key();
    let ephemeral = EphemeralSeed::try_from([0x5a; 32].as_slice()).expect("seed");
    let rendered = format!("{seed:?} {identity:?} {seal:?} {ephemeral:?}");
    assert_eq!(
        rendered,
        "IdentitySeed(..) HybridIdentity(..) LocalSealKey(..) EphemeralSeed(..)"
    );
    assert!(!rendered.contains("5a"), "secret hex leaked into Debug");
    assert!(!rendered.contains(&hex::encode(identity.public_key().as_bytes())));
}
