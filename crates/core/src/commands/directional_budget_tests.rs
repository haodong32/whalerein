use super::*;

#[test]
fn outbound_request_is_bounded_by_the_lower_directional_envelope() {
    let request = build_request(
        "request",
        "host",
        "device",
        RequestKind::Query,
        "",
        Vec::new(),
        now_unix_ms() + 1_000,
        "channel",
        vec![7; 2048],
    );
    let encoded = request.encoded_len() as u64;
    assert!(ensure_forwardable_with(&request, encoded + 16).is_ok());
    assert!(ensure_forwardable_with(&request, encoded).is_ok());
    let error = ensure_forwardable_with(&request, encoded - 1).unwrap_err();
    assert_eq!(error.code(), "payload_too_large");
    assert!(matches!(
        error,
        CoreError::Api {
            code: Some(ErrorCode::PayloadTooLarge),
            ..
        }
    ));
}

#[test]
fn a_larger_local_override_is_not_clamped_before_the_peer_minimum() {
    use crate::access::transport::{TransportProfile, TransportSettings};

    let roomy = TransportBudget::resolve(&TransportSettings {
        profile: TransportProfile::Roomy,
        overrides: None,
    })
    .unwrap();
    let access = Arc::new(
        AccessClient::new(
            url::Url::parse("http://127.0.0.1:1").unwrap(),
            Some("token".into()),
        )
        .unwrap(),
    );
    let cache = Arc::new(Cache::open_in_memory([1u8; 32]).unwrap());
    let service = CommandService::new(access.clone(), cache.clone()).with_transport_budget(roomy);
    assert_eq!(service.outbound_envelope_bytes, roomy.envelope_bytes);
    let smaller = service
        .with_outbound_envelope(8 * 1024 * 1024)
        .outbound_envelope_bytes;
    assert_eq!(smaller, 8 * 1024 * 1024);

    // The peer minimum also applies to a re-created service.
    let service = CommandService::new(access, cache)
        .with_transport_budget(roomy)
        .with_outbound_envelope(roomy.envelope_bytes + 1);
    assert_eq!(service.outbound_envelope_bytes, roomy.envelope_bytes);
}

#[test]
fn stored_result_body_is_checked_before_decryption() {
    let state = RequestState {
        result_body: vec![0; 3],
        ..Default::default()
    };
    assert!(check_result_bound(&state, 3).is_ok());
    let error = check_result_bound(&state, 2).unwrap_err();
    assert_eq!(error.code(), "payload_too_large");
}

#[test]
fn admitted_result_bound_never_exceeds_logical_envelope_bytes() {
    use crate::access::transport::{TransportProfile, TransportSettings};

    let compact = TransportBudget::resolve(&TransportSettings {
        profile: TransportProfile::Compact,
        overrides: None,
    })
    .unwrap();
    let access = Arc::new(
        AccessClient::new(
            url::Url::parse("http://127.0.0.1:1").unwrap(),
            Some("token".into()),
        )
        .unwrap(),
    );
    let cache = Arc::new(Cache::open_in_memory([2u8; 32]).unwrap());
    let service = CommandService::new(access, cache).with_transport_budget(compact);

    let request = HostRequest {
        transport: Some(RequestTransportMetadata {
            result_max_bytes: crate::access::http::https_body_limit(compact.envelope_bytes) as u64,
            ..Default::default()
        }),
        ..Default::default()
    };
    assert_eq!(
        service.admitted_result_bound(&request),
        compact.envelope_bytes,
        "pre-download ciphertext bound must not exceed logical envelope_bytes"
    );
}
