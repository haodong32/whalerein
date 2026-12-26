//! The shared endpoint vector table every caller must agree on.
//!
//! `proto/v1/endpoint_url_vectors.json` is also read by the desktop UI test and
//! by the per-caller tests that own a narrower scope. This suite is the single
//! place where the grammar itself is pinned against the table.

use serde_json::Value;
use whalerein_endpoint::{
    parse_http_endpoint, parse_origin, parse_websocket_url, require_no_query_or_fragment,
    require_root_path, EndpointError, LoopbackHttp,
};

fn vectors() -> Value {
    serde_json::from_str(include_str!("../../../proto/v1/endpoint_url_vectors.json"))
        .expect("shared endpoint vectors are valid JSON")
}

fn section<'a>(vectors: &'a Value, name: &str) -> &'a Value {
    &vectors[name]
}

fn strings<'a>(section: &'a Value, key: &str) -> Vec<&'a str> {
    section[key]
        .as_array()
        .unwrap_or_else(|| panic!("{key} must be an array"))
        .iter()
        .map(|value| value.as_str().expect("vector entries must be strings"))
        .collect()
}

/// The Host scope rule: an HTTP(S) origin with no path, query or fragment.
fn host_origin(value: &str, loopback: LoopbackHttp) -> Result<(), EndpointError> {
    let url = parse_http_endpoint(value, loopback)?;
    require_root_path(&url)?;
    require_no_query_or_fragment(&url)
}

#[test]
fn cloud_origin_vectors_match_the_shared_grammar() {
    let vectors = vectors();
    let origin = section(&vectors, "origin");
    for value in strings(origin, "accepted")
        .into_iter()
        .chain(strings(origin, "loopback_http"))
    {
        let parsed = parse_origin(value).unwrap_or_else(|error| {
            panic!("shared origin vector was rejected: {value:?}: {error:?}")
        });
        assert_eq!(parsed.path(), "/", "vector {value:?} must normalize");
        assert_eq!(parsed.query(), None, "vector {value:?} must drop a query");
        assert_eq!(
            parsed.fragment(),
            None,
            "vector {value:?} must drop a fragment"
        );
    }
    for value in strings(origin, "rejected") {
        assert!(
            parse_origin(value).is_err(),
            "shared origin vector was accepted: {value:?}"
        );
    }
}

#[test]
fn hub_origin_vectors_match_the_shared_grammar() {
    let vectors = vectors();
    let origin = section(&vectors, "hub_origin");
    for value in strings(origin, "accepted") {
        assert!(
            host_origin(value, LoopbackHttp::Forbidden).is_ok(),
            "shared Host origin vector was rejected without loopback: {value:?}"
        );
        assert!(
            host_origin(value, LoopbackHttp::Aliases).is_ok(),
            "shared Host origin vector was rejected with loopback: {value:?}"
        );
    }
    for value in strings(origin, "loopback_http") {
        assert!(
            host_origin(value, LoopbackHttp::Aliases).is_ok(),
            "shared loopback origin vector was rejected: {value:?}"
        );
        assert!(
            host_origin(value, LoopbackHttp::Forbidden).is_err(),
            "loopback origin vector was accepted without the fixture: {value:?}"
        );
    }
    for value in strings(origin, "rejected") {
        assert!(
            host_origin(value, LoopbackHttp::Aliases).is_err(),
            "shared rejected Host origin vector was accepted: {value:?}"
        );
    }
}

#[test]
fn openable_vectors_match_the_shared_grammar() {
    // The desktop opener trims the raw value and then allows paths, queries and
    // fragments for HTTPS, plus plain HTTP to 127.0.0.1 only.
    let vectors = vectors();
    let openable = section(&vectors, "openable");
    for value in strings(openable, "accepted") {
        assert!(
            parse_http_endpoint(value.trim(), LoopbackHttp::AddressOnly).is_ok(),
            "shared openable vector was rejected: {value:?}"
        );
    }
    for value in strings(openable, "rejected") {
        assert!(
            parse_http_endpoint(value.trim(), LoopbackHttp::AddressOnly).is_err(),
            "shared openable vector was accepted: {value:?}"
        );
    }
}

#[test]
fn relay_url_vectors_match_the_shared_websocket_grammar() {
    // The relay section mixes bare `host:port` spellings (the desktop UI's
    // legacy relay projection; its shared-vector UI test pins those) with
    // `ws://`/`wss://` endpoints that the shared grammar parses. Every URL-form
    // entry must agree with the strict WebSocket grammar after the caller's
    // surrounding-whitespace trim; embedded controls/whitespace and an empty
    // port must stay rejected. Bare forms are deliberately outside the shared
    // Rust grammar: the persisted legacy relay field is display-only and the
    // Host's `set_standalone_relay` command refuses relay addresses, so the
    // only accepted bare forms must stay rejected here.
    let vectors = vectors();
    let relay = section(&vectors, "relay");
    let mut url_forms = 0;
    let mut bare_forms = 0;
    for value in strings(relay, "accepted") {
        if !value.contains("://") {
            bare_forms += 1;
            assert!(
                parse_websocket_url(value.trim()).is_err(),
                "bare relay vector must stay a desktop-UI-only legacy display form: {value:?}"
            );
            continue;
        }
        url_forms += 1;
        assert!(
            parse_websocket_url(value.trim()).is_ok(),
            "shared relay URL vector was rejected: {value:?}"
        );
    }
    for value in strings(relay, "rejected") {
        if !value.contains("://") {
            assert!(
                parse_websocket_url(value.trim()).is_err(),
                "rejected bare relay vector was accepted by the shared grammar: {value:?}"
            );
            continue;
        }
        url_forms += 1;
        assert!(
            parse_websocket_url(value.trim()).is_err(),
            "shared relay URL vector was accepted: {value:?}"
        );
    }
    assert!(
        url_forms > 0,
        "the relay section must keep URL-form vectors pinned here"
    );
    assert!(
        bare_forms > 0,
        "the relay section must keep the legacy bare-form vectors pinned as UI-only"
    );
}
