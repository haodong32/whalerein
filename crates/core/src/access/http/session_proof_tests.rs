use super::*;
use prost::Message as _;
use ring::signature::KeyPair as _;

#[test]
fn proof_canonical_matches_the_host_contract() {
    let hash = [0u8; 32];
    assert_eq!(
        session_proof_input(
            "session-1",
            "host-1",
            "device-1",
            "channel-1",
            &hash,
            1_700_000_000_000,
            1_700_000_030_000,
        ),
        "whalerein/v1/session-proof|session-1|host-1|device-1|channel-1|AAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAAA|1700000000000|1700000030000"
    );
}

#[test]
fn proof_signature_matches_the_host_fixture() {
    let key = URL_SAFE_NO_PAD
        .decode("MFECAQEwBQYDK2VwBCIEIEBVX8_htq2WRPytz3dGchBV_l5P71a1KpuAcmnIP6ZygSEAXWqO2VXVBSivN9KHeV_rF-5fFt_FgKfvsPPpM7FJKcs")
        .unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(&key).unwrap();
    let hash = [0u8; 32];
    let input = session_proof_input(
        "session-1",
        "host-1",
        "device-1",
        "channel-1",
        &hash,
        1_700_000_000_000,
        1_700_000_030_000,
    );
    assert_eq!(
        URL_SAFE_NO_PAD.encode(pair.sign(input.as_bytes()).as_ref()),
        "3OjP2K7k06XZdOnaCjcz9aXeHNw9Dqea41uUOiei_5U5JNvDIf_Biii4leS6l8sef92yEXlam0IOuGMAFzXeBw"
    );
}

#[test]
fn the_in_band_proof_encodes_the_golden_host_contract() {
    // The proof now travels inside SIGMA-I message 3 as
    // `ChannelFinish.session_proof`; it must encode the exact byte-identical
    // Host contract, so the golden signature stays unchanged.
    let key = URL_SAFE_NO_PAD
        .decode("MFECAQEwBQYDK2VwBCIEIEBVX8_htq2WRPytz3dGchBV_l5P71a1KpuAcmnIP6ZygSEAXWqO2VXVBSivN9KHeV_rF-5fFt_FgKfvsPPpM7FJKcs")
        .unwrap();
    let material = SessionProofKey {
        session_id: "session-1".into(),
        proof_key: zeroize::Zeroizing::new(key),
    };
    let proof = signed_session_proof(
        &material,
        "host-1",
        "device-1",
        "channel-1",
        &[0u8; 32],
        1_700_000_000_000,
        1_700_000_030_000,
    )
    .unwrap();
    assert_eq!(proof.session_id, "session-1");
    assert_eq!(proof.host_id, "host-1");
    assert_eq!(proof.device_id, "device-1");
    // The channel id is the SIGMA-I negotiation id, not the derived
    // application channel id.
    assert_eq!(proof.channel_id, "channel-1");
    assert_eq!(proof.transcript_hash, vec![0u8; 32]);
    assert_eq!(proof.issued_at_unix_ms, 1_700_000_000_000);
    assert_eq!(proof.expires_at_unix_ms, 1_700_000_030_000);
    assert_eq!(
        URL_SAFE_NO_PAD.encode(&proof.signature),
        "3OjP2K7k06XZdOnaCjcz9aXeHNw9Dqea41uUOiei_5U5JNvDIf_Biii4leS6l8sef92yEXlam0IOuGMAFzXeBw"
    );
    // The serialized proof decodes back to the same message.
    let decoded =
        <whalerein_proto::SessionProof as prost::Message>::decode(proof.encode_to_vec().as_slice())
            .unwrap();
    assert_eq!(decoded, proof);
}

#[test]
fn a_proof_signed_over_a_wrong_transcript_hash_cannot_verify() {
    let key = URL_SAFE_NO_PAD
        .decode("MFECAQEwBQYDK2VwBCIEIEBVX8_htq2WRPytz3dGchBV_l5P71a1KpuAcmnIP6ZygSEAXWqO2VXVBSivN9KHeV_rF-5fFt_FgKfvsPPpM7FJKcs")
        .unwrap();
    let material = SessionProofKey {
        session_id: "session-1".into(),
        proof_key: zeroize::Zeroizing::new(key),
    };
    let pre_finish = [0u8; 32];
    let wrong_pre_finish = [1u8; 32];
    let signed = signed_session_proof(
        &material,
        "host-1",
        "device-1",
        "channel-1",
        &pre_finish,
        1_700_000_000_000,
        1_700_000_030_000,
    )
    .unwrap();
    // The Host rebuilds the canonical text from its own pre-finish hash; a
    // proof that signed anything else must not verify against it.
    let host_input = session_proof_input(
        "session-1",
        "host-1",
        "device-1",
        "channel-1",
        &pre_finish,
        1_700_000_000_000,
        1_700_000_030_000,
    );
    let wrong_input = session_proof_input(
        "session-1",
        "host-1",
        "device-1",
        "channel-1",
        &wrong_pre_finish,
        1_700_000_000_000,
        1_700_000_030_000,
    );
    assert_ne!(host_input, wrong_input);
    let forged = signed_session_proof(
        &material,
        "host-1",
        "device-1",
        "channel-1",
        &wrong_pre_finish,
        1_700_000_000_000,
        1_700_000_030_000,
    )
    .unwrap();
    let document = URL_SAFE_NO_PAD
        .decode("MFECAQEwBQYDK2VwBCIEIEBVX8_htq2WRPytz3dGchBV_l5P71a1KpuAcmnIP6ZygSEAXWqO2VXVBSivN9KHeV_rF-5fFt_FgKfvsPPpM7FJKcs")
        .unwrap();
    let pair = Ed25519KeyPair::from_pkcs8(&document).unwrap();
    let public_key = pair.public_key();
    assert!(ring::signature::UnparsedPublicKey::new(
        &ring::signature::ED25519,
        public_key.as_ref()
    )
    .verify(host_input.as_bytes(), &signed.signature)
    .is_ok());
    assert!(ring::signature::UnparsedPublicKey::new(
        &ring::signature::ED25519,
        public_key.as_ref()
    )
    .verify(host_input.as_bytes(), &forged.signature)
    .is_err());
}
