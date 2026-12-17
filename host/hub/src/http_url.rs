//! HTTP(S) endpoint checks and Host routing helpers for the Hub and desktop Host.
//!
//! The endpoint grammar itself lives once in `whalerein-endpoint`; this module
//! keeps the scope wrapper the two Host runtimes share: the Hub accepts origins
//! only, while the desktop opener and UI also accept paths, queries and
//! fragments. Callers add their own loopback policy by passing [`LoopbackHttp`].

use reqwest::Url;
use whalerein_endpoint::EndpointError;

pub use whalerein_endpoint::{
    encoded_endpoint, has_explicit_authority, is_loopback_host, require_no_query_or_fragment,
    require_root_path, LoopbackHttp,
};

/// Validate one Host routing identifier against the shared wire contract.
///
/// The Hub, the desktop Host and Core all use the same validator so a Host id
/// accepted at configuration or pairing time is routable in WebSocket channels,
/// the Host bearer credential and HTTP path segments. In particular exact
/// `.`/`..` segments and backslashes are refused, while normal dotted ids such
/// as `studio.example` and path punctuation such as `?`, `%`, `&` and `;`
/// remain valid (and are percent-encoded at request sites).
pub fn validate_routing_host_id(value: &str) -> Result<(), whalerein_proto::IdError> {
    whalerein_proto::validate_id(whalerein_proto::IdKind::Host, value)
}

/// Boolean form of [`validate_routing_host_id`].
pub fn valid_routing_host_id(value: &str) -> bool {
    validate_routing_host_id(value).is_ok()
}

/// Why a shared HTTP(S) endpoint check failed.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum HttpUrlError {
    /// The value is not a well-formed URL after its authority.
    Invalid,
    /// The value has no non-empty authority or host.
    MissingHost,
    /// The scheme is not HTTPS and plain HTTP is not allowed for the host.
    Insecure,
    /// The authority embeds a username or password.
    Credentials,
    /// The URL carries an explicit port 0.
    ZeroPort,
}

/// Parse one HTTP(S) endpoint and apply the rules every Host shares.
///
/// The caller owns the scope rules. This function only enforces the parts that
/// must never drift between hosts: a well-formed authority, HTTPS or an
/// allowed loopback HTTP host, no embedded credentials, no port 0 and no
/// whitespace/control bytes. Paths, queries and fragments are preserved so the
/// Hub can require an origin while the desktop opener accepts full URLs.
pub fn validate_http_endpoint(value: &str, loopback: LoopbackHttp) -> Result<Url, HttpUrlError> {
    whalerein_endpoint::parse_http_endpoint(value, loopback).map_err(|error| match error {
        EndpointError::Invalid | EndpointError::InvalidPort => HttpUrlError::Invalid,
        EndpointError::Insecure => HttpUrlError::Insecure,
        EndpointError::Credentials => HttpUrlError::Credentials,
        EndpointError::ZeroPort => HttpUrlError::ZeroPort,
        _ => HttpUrlError::MissingHost,
    })
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn authority_rules_are_shared_across_hosts() {
        for value in [
            "https://account.test",
            "HTTPS://Account.Test",
            "https://account.test:8443/path?x=1#frag",
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            let policy = if value.starts_with("http://") {
                LoopbackHttp::Aliases
            } else {
                LoopbackHttp::Forbidden
            };
            assert!(
                validate_http_endpoint(value, policy).is_ok(),
                "shared endpoint vector was rejected: {value:?}"
            );
        }
        for (value, error) in [
            ("https://", HttpUrlError::MissingHost),
            ("https:///path", HttpUrlError::MissingHost),
            ("https://:443/path", HttpUrlError::MissingHost),
            ("https://\\example.test", HttpUrlError::MissingHost),
            ("https://example.test\\path", HttpUrlError::MissingHost),
            ("https:/example.test", HttpUrlError::MissingHost),
            ("mailto:ops@example.test", HttpUrlError::MissingHost),
            ("https://example.test:65536", HttpUrlError::Invalid),
            ("ftp://example.test", HttpUrlError::Insecure),
            ("http://account.test", HttpUrlError::Insecure),
            ("https://user@example.test", HttpUrlError::Credentials),
            ("https://user:pass@example.test", HttpUrlError::Credentials),
            ("https://example.test:0", HttpUrlError::ZeroPort),
        ] {
            assert_eq!(
                validate_http_endpoint(value, LoopbackHttp::Forbidden),
                Err(error),
                "unexpected shared endpoint result for {value:?}"
            );
        }
        assert_eq!(
            validate_http_endpoint("http://localhost:8080", LoopbackHttp::AddressOnly),
            Err(HttpUrlError::Insecure)
        );
        assert_eq!(
            validate_http_endpoint("http://127.0.0.1:8080", LoopbackHttp::Forbidden),
            Err(HttpUrlError::Insecure)
        );
    }

    #[test]
    fn routing_host_ids_reject_path_traversal_and_keep_encoded_punctuation() {
        for valid in [
            "host-1",
            "studio.example",
            "team?mac",
            "team%20mac",
            "team&mac",
            "team;mac",
        ] {
            assert!(
                valid_routing_host_id(valid),
                "valid Host id rejected: {valid:?}"
            );
        }
        for invalid in ["", ".", "..", r"a\b", "team:mac", "host+1", "host/1"] {
            assert!(
                !valid_routing_host_id(invalid),
                "path-unsafe Host id accepted: {invalid:?}"
            );
        }
    }
}
