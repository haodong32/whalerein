//! The one URL and origin endpoint grammar every WhaleRein component shares.
//!
//! Cloud origins, Core persisted Access URLs, Hub routing origins, desktop
//! opener links and WebSocket endpoints were validated by separate copies that
//! drifted. This crate owns the single implementation of the pieces those
//! validators must agree on:
//!
//! - the raw explicit-authority check that runs before `Url` normalization
//!   (hostless, backslash-ambiguous, control/whitespace and userinfo spellings
//!   would otherwise parse into a different endpoint),
//! - origin parsing/canonicalization,
//! - the HTTPS-or-loopback-HTTP policy, credential rejection and explicit
//!   port-0 rejection,
//! - deterministic endpoint joining and origin/WebSocket-endpoint equality.
//!
//! Callers keep their scope rules (which loopback hosts are enabled, whether
//! paths or queries are allowed, which schemes an invitation may name) and map
//! [`EndpointError`] into their own error type.

use url::{Origin, Url};

/// Path every Access node serves its authenticated WebSocket endpoint on.
pub const WS_PATH: &str = "/v1/ws";

/// Which plain-HTTP loopback hosts a caller accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackHttp {
    /// HTTPS only.
    Forbidden,
    /// Plain HTTP only for `127.0.0.1`.
    AddressOnly,
    /// Plain HTTP for `127.0.0.1`, `localhost` and `[::1]`.
    Aliases,
}

impl LoopbackHttp {
    /// Whether plain HTTP is accepted for `host` under this policy.
    pub fn allows(self, host: &str) -> bool {
        match self {
            Self::Forbidden => false,
            Self::AddressOnly => host == "127.0.0.1",
            Self::Aliases => is_loopback_host(host),
        }
    }
}

/// Why an endpoint value was rejected.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum EndpointError {
    /// The value has no non-empty `scheme://` prefix.
    MissingScheme,
    /// The authority after `scheme://` is empty, starts with `:` or contains a
    /// backslash or control/whitespace character.
    MissingAuthority,
    /// The value contains a control character or whitespace outside the
    /// authority; the parser would silently percent-encode it instead.
    Control,
    /// The authority embeds userinfo (`@`).
    Credentials,
    /// The value does not parse as an absolute URL.
    Invalid,
    /// The value has an unusable port (for example one above 65535).
    InvalidPort,
    /// The parsed URL has no host or cannot be a base URL.
    MissingHost,
    /// The scheme is not HTTPS and plain HTTP is not allowed for the host.
    Insecure,
    /// The URL carries an explicit port 0.
    ZeroPort,
    /// The URL is not an origin: it carries a query, fragment or foreign path.
    NotAnOrigin,
    /// The scheme is not one this endpoint kind accepts.
    UnsupportedScheme,
}

/// Whether `host` is one of the loopback aliases a local fixture may accept.
pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "127.0.0.1" | "localhost" | "::1" | "[::1]")
}

/// Whether `value` contains a control character or any whitespace.
///
/// The URL parser silently percent-encodes such bytes in paths, so raw
/// configuration values are rejected before normalization instead.
pub fn contains_control_or_whitespace(value: &str) -> bool {
    value
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
}

/// Check the raw explicit authority after `scheme://`.
///
/// This must run before `Url::parse`: the parser normalizes `https:///path`
/// into host `path` and treats a backslash as a path separator for special
/// schemes, so a malformed raw value would silently become a different
/// endpoint. Credentials are refused here too: no Cloud origin, WebSocket
/// endpoint or pairing endpoint may carry userinfo.
pub fn explicit_authority(value: &str) -> Result<(), EndpointError> {
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(EndpointError::MissingScheme);
    };
    if scheme.is_empty() {
        return Err(EndpointError::MissingScheme);
    }
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    if authority.is_empty() || authority.starts_with(':') || authority.contains('\\') {
        return Err(EndpointError::MissingAuthority);
    }
    if authority
        .chars()
        .any(|character| character.is_control() || character.is_whitespace())
    {
        return Err(EndpointError::MissingAuthority);
    }
    if authority.contains('@') {
        return Err(EndpointError::Credentials);
    }
    Ok(())
}

/// Boolean form of [`explicit_authority`].
pub fn has_explicit_authority(value: &str) -> bool {
    explicit_authority(value).is_ok()
}

/// Parse one raw absolute URL after the shared raw-authority and control checks.
///
/// No scheme, HTTPS or origin rule is applied here; callers choose the policy
/// with [`validate_secure_http_url`], [`validate_origin_url`] and friends.
pub fn parse_raw(value: &str) -> Result<Url, EndpointError> {
    explicit_authority(value)?;
    if contains_control_or_whitespace(value) {
        return Err(EndpointError::Control);
    }
    Url::parse(value).map_err(|error| {
        if error == url::ParseError::InvalidPort {
            EndpointError::InvalidPort
        } else {
            EndpointError::Invalid
        }
    })
}

/// Validate the parsed parts every HTTP(S) endpoint shares.
///
/// The host must be present, the URL must be usable as a base and it must not
/// carry userinfo or an explicit port 0.
pub fn validate_http_url(url: &Url) -> Result<(), EndpointError> {
    if url.cannot_be_a_base() || url.host_str().filter(|host| !host.is_empty()).is_none() {
        return Err(EndpointError::MissingHost);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(EndpointError::Credentials);
    }
    if url.port() == Some(0) {
        return Err(EndpointError::ZeroPort);
    }
    Ok(())
}

/// Validate the HTTPS-or-loopback-HTTP policy for one parsed URL.
pub fn validate_secure_http_url(url: &Url, loopback: LoopbackHttp) -> Result<(), EndpointError> {
    validate_http_url(url)?;
    let host = url.host_str().unwrap_or_default();
    let secure = url.scheme() == "https" || (url.scheme() == "http" && loopback.allows(host));
    if !secure {
        return Err(EndpointError::Insecure);
    }
    Ok(())
}

/// Reject a query or fragment on a value that must be an origin.
pub fn require_no_query_or_fragment(url: &Url) -> Result<(), EndpointError> {
    if url.query().is_some() || url.fragment().is_some() {
        return Err(EndpointError::NotAnOrigin);
    }
    Ok(())
}

/// Reject a path other than the root slash on a value that must be an origin.
pub fn require_root_path(url: &Url) -> Result<(), EndpointError> {
    if url.path() != "/" {
        return Err(EndpointError::NotAnOrigin);
    }
    Ok(())
}

/// Validate an already parsed HTTP(S) origin.
///
/// The raw string must have been checked with [`parse_raw`] first because this
/// function cannot see malformed authority spellings that `Url::parse` already
/// normalized. A path is allowed so callers can normalize it away; queries and
/// fragments are not part of an origin.
pub fn validate_origin_url(url: &Url, loopback: LoopbackHttp) -> Result<(), EndpointError> {
    validate_secure_http_url(url, loopback)?;
    require_no_query_or_fragment(url)
}

/// Parse one raw HTTP(S) endpoint and apply the shared authority policy.
///
/// Paths, queries and fragments are preserved: callers that require an origin
/// add [`require_root_path`] and [`require_no_query_or_fragment`].
pub fn parse_http_endpoint(value: &str, loopback: LoopbackHttp) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_secure_http_url(&url, loopback)?;
    Ok(url)
}

/// Reduce a validated origin URL to `scheme://host[:port]/`.
///
/// Relative endpoint joins always resolve from the root so a base-path spelling
/// cannot move a request to another prefix.
pub fn canonical_origin(mut url: Url) -> Url {
    url.set_path("/");
    url.set_query(None);
    url.set_fragment(None);
    url
}

/// Parse and canonicalize one Cloud-style service origin.
///
/// HTTPS is required outside loopback; a path is accepted for compatibility
/// and normalized to the root origin, while queries and fragments are refused.
pub fn parse_origin(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_origin_url(&url, LoopbackHttp::Aliases)?;
    Ok(canonical_origin(url))
}

/// Parse one `ws://` or `wss://` endpoint without rewriting its path.
///
/// This is the grammar an Access relay URL must satisfy; callers that derive
/// the endpoint themselves use [`normalized_websocket_url`].
pub fn parse_websocket_url(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    match url.scheme() {
        "ws" | "wss" => Ok(url),
        _ => Err(EndpointError::UnsupportedScheme),
    }
}

/// Parse one WebSocket endpoint and normalize it to the canonical form.
///
/// `ws`/`wss` are kept and `http`/`https` map to `ws`/`wss`; the path is always
/// [`WS_PATH`] and any query or fragment is dropped.
pub fn normalized_websocket_url(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "wss" | "https" => "wss",
        "ws" | "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    normalize_websocket_endpoint(url, scheme)
}

/// Derive the WebSocket endpoint that shares an Access origin's host and port.
pub fn websocket_from_access(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    normalize_websocket_endpoint(url, scheme)
}

fn normalize_websocket_endpoint(mut url: Url, scheme: &str) -> Result<Url, EndpointError> {
    url.set_scheme(scheme).map_err(|_| EndpointError::Invalid)?;
    url.set_path(WS_PATH);
    url.set_query(None);
    url.set_fragment(None);
    Ok(url)
}

/// Whether two endpoint spellings name the same HTTP(S) origin.
///
/// Scheme, host and port are compared, so a missing trailing slash, a default
/// port or a different host case is not a different origin. A path-bearing
/// Access base stays the same origin as the route that advertises it. Values
/// that do not parse fall back to a trailing-slash string comparison.
pub fn same_origin(left: &str, right: &str) -> bool {
    match (Url::parse(left), Url::parse(right)) {
        (Ok(left), Ok(right)) => same_parsed_origin(&left, &right),
        _ => left.trim_end_matches('/') == right.trim_end_matches('/'),
    }
}

fn same_parsed_origin(left: &Url, right: &Url) -> bool {
    let (left_origin, right_origin) = (left.origin(), right.origin());
    match (&left_origin, &right_origin) {
        // Opaque origins all compare equal; require a real tuple origin.
        (Origin::Tuple(..), Origin::Tuple(..)) => left_origin == right_origin,
        _ => left == right,
    }
}

/// Whether two WebSocket endpoint spellings resolve to the same endpoint.
///
/// Both sides are normalized ([`normalized_websocket_url`]) so `ws`/`http`,
/// `wss`/`https`, a missing default path and a missing port do not look like
/// different endpoints. Unparseable values fall back to exact string equality.
pub fn same_websocket_endpoint(left: &str, right: &str) -> bool {
    match (
        normalized_websocket_url(left),
        normalized_websocket_url(right),
    ) {
        (Ok(left), Ok(right)) => left == right,
        _ => left == right,
    }
}

/// Join literal path segments onto an already validated origin.
///
/// Every byte outside RFC 3986's unreserved set is percent-encoded so a routing
/// identifier cannot truncate the request path or decode into a different id.
pub fn encoded_endpoint(base: &str, segments: &[&str]) -> String {
    const HEX: &[u8; 16] = b"0123456789ABCDEF";
    let mut endpoint = base.trim_end_matches('/').to_string();
    for segment in segments {
        endpoint.push('/');
        for byte in segment.bytes() {
            if byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'.' | b'_' | b'~') {
                endpoint.push(byte as char);
            } else {
                endpoint.push('%');
                endpoint.push(HEX[(byte >> 4) as usize] as char);
                endpoint.push(HEX[(byte & 0x0f) as usize] as char);
            }
        }
    }
    endpoint
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn raw_authority_rejects_ambiguous_spellings_before_normalization() {
        for value in [
            "",
            "not a url",
            "https:/example.test",
            "https://",
            "https:///example.test",
            "https://:443/path",
            "https://\\example.test",
            "https://\\\\example.test",
            "https://example.test\\path",
            "https://\texample.test",
            "https://example.test\n",
            "https://example.test/a b",
            "://example.test",
        ] {
            assert!(
                parse_raw(value).is_err(),
                "accepted ambiguous authority {value:?}"
            );
        }
        for value in [
            "https://example.test",
            "https://example.test:8443",
            "http://127.0.0.1:8080",
            "http://[::1]:8080",
            "wss://relay.example.test/v1/ws",
        ] {
            assert!(
                has_explicit_authority(value),
                "rejected explicit authority {value:?}"
            );
            assert!(parse_raw(value).is_ok(), "rejected parseable URL {value:?}");
        }
        assert_eq!(
            explicit_authority("https://user:pass@example.test"),
            Err(EndpointError::Credentials)
        );
        assert!(!has_explicit_authority("https://user@example.test"));
    }

    #[test]
    fn secure_policy_rejects_plain_http_outside_the_enabled_loopback_hosts() {
        assert!(validate_http_url(&Url::parse("https://example.test").unwrap()).is_ok());
        assert_eq!(
            validate_http_url(&Url::parse("https://example.test:0").unwrap()),
            Err(EndpointError::ZeroPort)
        );
        assert_eq!(
            validate_secure_http_url(
                &Url::parse("http://127.0.0.1:8080").unwrap(),
                LoopbackHttp::Forbidden
            ),
            Err(EndpointError::Insecure)
        );
        assert_eq!(
            validate_secure_http_url(
                &Url::parse("http://localhost:8080").unwrap(),
                LoopbackHttp::AddressOnly
            ),
            Err(EndpointError::Insecure)
        );
        for (value, policy) in [
            ("http://127.0.0.1:8080", LoopbackHttp::AddressOnly),
            ("http://127.0.0.1:8080", LoopbackHttp::Aliases),
            ("http://localhost:8080", LoopbackHttp::Aliases),
            ("http://[::1]:8080", LoopbackHttp::Aliases),
            ("http://[0:0:0:0:0:0:0:1]:8080", LoopbackHttp::Aliases),
            ("https://example.test", LoopbackHttp::Forbidden),
        ] {
            assert!(
                validate_secure_http_url(&Url::parse(value).unwrap(), policy).is_ok(),
                "rejected {value:?} under {policy:?}"
            );
        }
    }

    #[test]
    fn origin_policy_rejects_queries_fragments_and_foreign_paths() {
        for rejected in [
            "https://example.test?x=1",
            "https://example.test/?x=1",
            "https://example.test#frag",
            "http://example.test",
            "ftp://example.test",
            "https://example.test:0",
        ] {
            assert!(
                parse_origin(rejected).is_err(),
                "accepted non-origin {rejected:?}"
            );
        }
        assert_eq!(
            parse_origin("https://example.test:8443/base")
                .unwrap()
                .as_str(),
            "https://example.test:8443/"
        );
        assert_eq!(
            parse_origin("http://localhost:8080").unwrap().as_str(),
            "http://localhost:8080/"
        );
        let hub = parse_http_endpoint("https://account.test:443", LoopbackHttp::Forbidden).unwrap();
        assert!(require_root_path(&hub).is_ok());
        assert_eq!(
            require_root_path(&Url::parse("https://account.test/path").unwrap()),
            Err(EndpointError::NotAnOrigin)
        );
        assert_eq!(
            require_no_query_or_fragment(&Url::parse("https://account.test/?x=1").unwrap()),
            Err(EndpointError::NotAnOrigin)
        );
    }

    #[test]
    fn websocket_grammar_normalizes_scheme_path_and_default_port() {
        assert_eq!(
            normalized_websocket_url("https://access.test:8080/some/path")
                .unwrap()
                .as_str(),
            "wss://access.test:8080/v1/ws"
        );
        assert_eq!(
            normalized_websocket_url("wss://access.test")
                .unwrap()
                .as_str(),
            "wss://access.test/v1/ws"
        );
        assert_eq!(
            websocket_from_access("http://access.test:8080/base")
                .unwrap()
                .as_str(),
            "ws://access.test:8080/v1/ws"
        );
        assert_eq!(
            websocket_from_access("https://access.test")
                .unwrap()
                .as_str(),
            "wss://access.test/v1/ws"
        );
        // A relay endpoint keeps its own path but must be a WebSocket scheme.
        assert_eq!(
            parse_websocket_url("ws://relay.example.test:8443/v1/ws")
                .unwrap()
                .path(),
            "/v1/ws"
        );
        for rejected in [
            "http://relay.example.test:8443",
            "wss://user:pass@relay.example.test/v1/ws",
            "wss://relay.example.test:0/v1/ws",
            "ws:///relay.example.test/v1/ws",
            "ws://\\relay.example.test/v1/ws",
        ] {
            assert!(
                parse_websocket_url(rejected).is_err(),
                "accepted invalid WebSocket endpoint {rejected:?}"
            );
        }
        assert!(websocket_from_access("ftp://access.test").is_err());
    }

    #[test]
    fn origin_and_websocket_equality_normalize_spellings() {
        assert!(same_origin("https://a.test", "https://a.test/"));
        assert!(same_origin("https://a.test:443", "https://a.test"));
        assert!(same_origin("HTTPS://A.Test", "https://a.test"));
        assert!(same_origin("https://a.test/base", "https://a.test"));
        assert!(!same_origin("https://a.test", "https://b.test"));
        assert!(!same_origin("https://a.test", "https://a.test:8443"));
        // Opaque origins all compare equal; they must fall back to URL equality.
        assert!(!same_origin(
            "mailto:a@example.test",
            "mailto:b@example.test"
        ));
        assert!(same_websocket_endpoint(
            "wss://access.test",
            "wss://access.test/v1/ws"
        ));
        assert!(same_websocket_endpoint(
            "wss://access.test",
            "https://access.test"
        ));
        assert!(!same_websocket_endpoint(
            "wss://access.test",
            "wss://other.test"
        ));
        // Unparseable spellings fall back to exact string equality.
        assert!(same_websocket_endpoint(
            "wss://access.test:0",
            "wss://access.test:0"
        ));
        assert!(!same_websocket_endpoint(
            "wss://access.test",
            "wss://access.test:8443"
        ));
    }

    #[test]
    fn endpoint_joining_encodes_every_ambiguous_segment() {
        for (host_id, encoded) in [
            ("studio.example", "studio.example"),
            ("team?mac", "team%3Fmac"),
            ("team%20mac", "team%2520mac"),
            ("team&mac", "team%26mac"),
            ("team;mac", "team%3Bmac"),
            ("host@1", "host%401"),
        ] {
            assert_eq!(
                encoded_endpoint(
                    "https://access.test/",
                    &["v1", "hosts", host_id, "devices", "dev?1", "revocation"],
                ),
                format!("https://access.test/v1/hosts/{encoded}/devices/dev%3F1/revocation"),
                "unexpected encoded endpoint for {host_id:?}"
            );
        }
    }
}
