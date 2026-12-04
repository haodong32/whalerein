use super::*;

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
