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
//! - the loopback-only plaintext rule shared by HTTP and WebSocket endpoints,
//! - deterministic endpoint joining and origin/WebSocket-endpoint equality.
//!
//! Callers keep their scope rules (which loopback hosts are enabled, whether
//! paths or queries are allowed, which schemes an invitation may name) and map
//! [`EndpointError`] into their own error type.

use url::Url;

/// Path every Access node serves its authenticated WebSocket endpoint on.
pub const WS_PATH: &str = "/v1/ws";

/// Largest raw endpoint value (UTF-8 bytes after the caller's surrounding
/// whitespace trim) the bounded callers accept.
///
/// The desktop Host bounds the opener URL (`validate_external_url`) and the
/// Standalone access origin (`validate_access_origin`) with this same limit,
/// and the desktop UI mirrors it in `safeHttpUrl`/`safeOrigin`. It is a byte
/// bound, not a JavaScript UTF-16 code-unit count, so a short-looking
/// multi-byte host cannot slip past one side only. Valid origins sit far below
/// it (a DNS host is at most 253 bytes); the bound is a defensive size cap for
/// pasted values, not a grammar rule.
pub const MAX_ENDPOINT_URL_BYTES: usize = 2048;

/// How much plaintext transport one caller accepts.
///
/// The shared grammar never rewrites a scheme. Callers choose the policy once
/// from the instance authority (Cloud is always [`StrictHttps`], Standalone is
/// [`StandaloneFlexible`]) and then hand it to every URL entry point.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum TransportSecurityPolicy {
    /// Cloud: HTTPS everywhere, plain HTTP only for the loopback aliases.
    StrictHttps,
    /// Self-hosted Standalone: HTTP and HTTPS on any host.
    ///
    /// This policy still forbids a silent `https` -> `http` downgrade through
    /// [`downgrade_conflict`]; a caller that replaces a bound origin must ask
    /// for that check explicitly because the grammar alone cannot see the
    /// previous value.
    StandaloneFlexible,
}

impl TransportSecurityPolicy {
    /// Whether plain HTTP/WebSocket is accepted for `host` under this policy.
    pub fn allows_plaintext(self, host: &str) -> bool {
        match self {
            Self::StrictHttps => LoopbackHttp::Aliases.allows(host),
            Self::StandaloneFlexible => true,
        }
    }
}

/// Which plain-HTTP loopback hosts a caller accepts.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum LoopbackHttp {
    /// HTTPS only.
    Forbidden,
    /// Plain HTTP only for `127.0.0.1`.
    AddressOnly,
    /// Plain HTTP for every IPv4 loopback address (`127.0.0.0/8`), `localhost`
    /// and `[::1]`.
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
    /// The value has no leading non-empty `scheme://` prefix with a valid
    /// scheme.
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
    /// The value has an unusable port: an empty port after a colon (`host:`),
    /// or one above 65535.
    InvalidPort,
    /// The parsed URL has no host or cannot be a base URL.
    MissingHost,
    /// The scheme is not HTTPS/wss and plaintext HTTP/WebSocket is not allowed
    /// for the host.
    Insecure,
    /// The URL carries an explicit port 0.
    ZeroPort,
    /// The URL is not an origin: it carries a query, fragment or foreign path.
    NotAnOrigin,
    /// The scheme is not one this endpoint kind accepts.
    UnsupportedScheme,
    /// A bound `https://` origin is being replaced by a same-authority
    /// `http://` value. The caller asked for an explicit refusal instead of a
    /// silent scheme rewrite.
    InsecureDowngrade,
}

/// Whether `host` is one of the loopback hosts the plaintext policies accept.
///
/// The loopback policy is deliberately the whole IPv4 loopback range
/// `127.0.0.0/8` plus the `localhost` and `[::1]` aliases. Every
/// `127.0.0.0/8` address is routed locally by the kernel, so it is as private
/// as `127.0.0.1`; the transport benchmark depends on distinct addresses
/// inside that range (`127.0.0.2` for the Host link and `127.0.0.3` for the
/// Client link) so it can shape the two links independently. A name such as
/// `127.0.0.1.evil.example` is a domain rather than an address and stays
/// outside the policy.
///
/// An IPv4-mapped IPv6 spelling (`[::ffff:127.0.0.1]`) is deliberately *not*
/// accepted: the shared vector contract (`proto/v1/endpoint_url_vectors.json`)
/// names `[::1]` as the only IPv6 loopback alias, and a plaintext transport
/// policy must not widen without a contract change. The mapped address does
/// loop back, so this is a fail-closed choice, not a security boundary;
/// [`is_local_network_host`] still classifies it as a local network for
/// diagnostics. Likewise the set stays the literal spellings: the RFC 1034
/// absolute-name form `localhost.` is classified as local by
/// [`is_local_network_host`] but is not added here for plaintext transport.
pub fn is_loopback_host(host: &str) -> bool {
    matches!(host, "localhost" | "::1" | "[::1]")
        || host
            .parse::<std::net::Ipv4Addr>()
            .is_ok_and(|address| address.is_loopback())
}

/// Whether `host` belongs to a local network rather than the public Internet.
///
/// A self-hosted Access node commonly runs on a home or office LAN, so a shell
/// needs this fact to explain a connection failure (local-network permission)
/// without guessing from the error text. The accepted set is:
///
/// - loopback (see [`is_loopback_host`]),
/// - RFC 1918 private IPv4 (`10/8`, `172.16/12`, `192.168/16`),
/// - IPv4 link-local (`169.254/16`),
/// - IPv4 shared address space (`100.64.0.0/10`, CGNAT and overlay networks
///   such as Tailscale),
/// - IPv6 unique-local (`fc00::/7`) and link-local (`fe80::/10`),
/// - the `.local` mDNS suffix and the `localhost`/`[::1]` aliases.
///
/// A dotted name that merely looks numeric (`192.168.1.1.evil.example`) is a
/// domain and is not local; only a parsed address qualifies. The classification
/// is a diagnostic/UX fact (for example explaining a local-network permission
/// timeout); it does not widen the plaintext transport policy, which stays the
/// narrower [`is_loopback_host`] alias set.
///
/// A single trailing dot (RFC 1034 absolute DNS spelling) classifies like the
/// dotless name, so `localhost.` and `macbook.local.` are local, matching the
/// DNS-equivalence rule in [`same_origin`] and [`downgrade_conflict`]. The URL
/// parser preserves that dot on a DNS host (unlike a numeric IPv4 spelling),
/// so callers that classify a parsed host see `localhost.` rather than
/// `localhost`.
pub fn is_local_network_host(host: &str) -> bool {
    // Only one dot is the absolute-name marker; `host..` stays a different
    // name and is not local.
    let host = host.strip_suffix('.').unwrap_or(host);
    if is_loopback_host(host) {
        return true;
    }
    let lowered = host.to_ascii_lowercase();
    if lowered == "localhost" || lowered.ends_with(".local") {
        return true;
    }
    let bare = host
        .strip_prefix('[')
        .and_then(|value| value.strip_suffix(']'))
        .unwrap_or(host);
    if let Ok(address) = bare.parse::<std::net::Ipv4Addr>() {
        let octets = address.octets();
        let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
        return address.is_private() || address.is_link_local() || is_cgnat;
    }
    if let Ok(address) = bare.parse::<std::net::Ipv6Addr>() {
        if let Some(mapped) = address.to_ipv4_mapped() {
            let octets = mapped.octets();
            let is_cgnat = octets[0] == 100 && (octets[1] & 0xc0) == 64;
            return mapped.is_loopback()
                || mapped.is_private()
                || mapped.is_link_local()
                || is_cgnat;
        }
        return address.is_loopback()
            || address.is_unique_local()
            || address.is_unicast_link_local();
    }
    false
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
///
/// The `scheme://` delimiter must lead the value. A `://` inside a later
/// path, query or fragment cannot stand in for the prefix: otherwise this
/// check would inspect one authority while `Url::parse` resolves another.
pub fn explicit_authority(value: &str) -> Result<(), EndpointError> {
    let Some((scheme, rest)) = value.split_once("://") else {
        return Err(EndpointError::MissingScheme);
    };
    let Some((first, tail)) = scheme.as_bytes().split_first() else {
        return Err(EndpointError::MissingScheme);
    };
    if !first.is_ascii_alphabetic()
        || !tail
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'+' | b'-' | b'.'))
    {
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
///
/// An empty port spelling (`host:`) is rejected here rather than normalized
/// away: the URL parser would silently treat it as the scheme's default port,
/// leaving values that [`same_origin`]/[`same_websocket_endpoint`] refuse to
/// treat as reflexive. Every endpoint parser funnels through this function, so
/// rejecting at this boundary keeps parsing and identity comparisons agreeing.
pub fn parse_raw(value: &str) -> Result<Url, EndpointError> {
    explicit_authority(value)?;
    if contains_control_or_whitespace(value) {
        return Err(EndpointError::Control);
    }
    if raw_authority_has_empty_port(value) {
        return Err(EndpointError::InvalidPort);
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

/// Validate one parsed HTTP(S) URL under an explicit transport policy.
///
/// [`TransportSecurityPolicy::StrictHttps`] is the existing Cloud rule.
/// [`TransportSecurityPolicy::StandaloneFlexible`] accepts plaintext HTTP on
/// any host; whether a specific replacement is a downgrade is a separate
/// decision made with [`downgrade_conflict`].
pub fn validate_secure_http_url_with_policy(
    url: &Url,
    policy: TransportSecurityPolicy,
) -> Result<(), EndpointError> {
    validate_http_url(url)?;
    let host = url.host_str().unwrap_or_default();
    let secure =
        url.scheme() == "https" || (url.scheme() == "http" && policy.allows_plaintext(host));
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

/// Validate an already parsed HTTP(S) origin under an explicit transport policy.
pub fn validate_origin_url_with_policy(
    url: &Url,
    policy: TransportSecurityPolicy,
) -> Result<(), EndpointError> {
    validate_secure_http_url_with_policy(url, policy)?;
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

/// Parse one raw HTTP(S) endpoint under an explicit transport policy.
pub fn parse_http_endpoint_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_secure_http_url_with_policy(&url, policy)?;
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
/// the endpoint themselves use [`normalized_websocket_url`]. Plaintext `ws://`
/// follows the loopback rule of plain HTTP: only the
/// [`LoopbackHttp::Aliases`] hosts may be named, everything else must use
/// `wss://`.
pub fn parse_websocket_url(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    match url.scheme() {
        "wss" => Ok(url),
        "ws" if allows_plaintext_websocket(&url) => Ok(url),
        "ws" => Err(EndpointError::Insecure),
        _ => Err(EndpointError::UnsupportedScheme),
    }
}

/// Parse one WebSocket endpoint and normalize it to the canonical form.
///
/// `ws`/`wss` are kept and `http`/`https` map to `ws`/`wss`; the path is always
/// [`WS_PATH`] and any query or fragment is dropped. A plaintext spelling is
/// accepted only for the loopback hosts allowed by [`LoopbackHttp::Aliases`]:
/// a non-loopback `ws`/`http` endpoint carries credentials and frames in the
/// clear and is rejected.
pub fn normalized_websocket_url(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "wss" | "https" => "wss",
        "ws" | "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    if scheme == "ws" && !allows_plaintext_websocket(&url) {
        return Err(EndpointError::Insecure);
    }
    normalize_websocket_endpoint(url, scheme)
}

/// Derive the WebSocket endpoint that shares an Access origin's host and port.
///
/// A plaintext Access origin only derives a plaintext endpoint for the
/// loopback hosts allowed by [`LoopbackHttp::Aliases`]; a non-loopback
/// plaintext origin is rejected because its derived endpoint would carry the
/// transport credential in the clear.
pub fn websocket_from_access(value: &str) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    if scheme == "ws" && !allows_plaintext_websocket(&url) {
        return Err(EndpointError::Insecure);
    }
    normalize_websocket_endpoint(url, scheme)
}

/// Parse one raw `ws://`/`wss://` endpoint under an explicit transport policy.
pub fn parse_websocket_url_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    match url.scheme() {
        "wss" => Ok(url),
        "ws" if allows_plaintext_websocket_with_policy(&url, policy) => Ok(url),
        "ws" => Err(EndpointError::Insecure),
        _ => Err(EndpointError::UnsupportedScheme),
    }
}

/// Parse and normalize one WebSocket endpoint under an explicit transport policy.
pub fn normalized_websocket_url_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "wss" | "https" => "wss",
        "ws" | "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    if scheme == "ws" && !allows_plaintext_websocket_with_policy(&url, policy) {
        return Err(EndpointError::Insecure);
    }
    normalize_websocket_endpoint(url, scheme)
}

/// Derive the WebSocket endpoint from an Access origin under an explicit policy.
///
/// The scheme is never rewritten: a plaintext origin stays plaintext only when
/// the policy accepts it, and an `https` origin always derives `wss`.
pub fn websocket_from_access_with_policy(
    value: &str,
    policy: TransportSecurityPolicy,
) -> Result<Url, EndpointError> {
    let url = parse_raw(value)?;
    validate_http_url(&url)?;
    let scheme = match url.scheme() {
        "https" => "wss",
        "http" => "ws",
        _ => return Err(EndpointError::UnsupportedScheme),
    };
    if scheme == "ws" && !allows_plaintext_websocket_with_policy(&url, policy) {
        return Err(EndpointError::Insecure);
    }
    normalize_websocket_endpoint(url, scheme)
}

/// Whether plaintext `ws://` is accepted for the parsed endpoint.
///
/// Plaintext WebSocket mirrors the plain-HTTP rule: credentials and frames must
/// not cross a network in the clear, so only loopback hosts are allowed. The
/// accepted set is [`LoopbackHttp::Aliases`], the same policy the persisted
/// Access origin and the invitation parser use.
fn allows_plaintext_websocket(url: &Url) -> bool {
    LoopbackHttp::Aliases.allows(url.host_str().unwrap_or_default())
}

fn allows_plaintext_websocket_with_policy(url: &Url, policy: TransportSecurityPolicy) -> bool {
    policy.allows_plaintext(url.host_str().unwrap_or_default())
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
/// port, a different host case or a single trailing dot (the RFC 1034 absolute
/// DNS spelling, `access.test.`) is not a different origin. A path-bearing
/// Access base stays the same origin as the route that advertises it.
///
/// Both raw values are validated here instead of trusting a caller to have
/// done it: userinfo, a backslash-ambiguous authority and an empty or unusable
/// port are not the same origin as anything, including an identical spelling.
/// Any invalid input returns `false` rather than falling back to string
/// equality.
pub fn same_origin(left: &str, right: &str) -> bool {
    match (comparable_origin(left), comparable_origin(right)) {
        (Some(left), Some(right)) => same_authority(&left, &right),
        _ => false,
    }
}

/// Whether `attempted` downgrades the same authority that `bound` serves over
/// a secure transport to a plaintext one.
///
/// The comparison is host plus effective port, so `https://access.test:8443`
/// followed by `http://access.test:8443` is a downgrade, while a different host
/// or port is a different server (the caller reports a mismatch instead). A
/// single trailing dot only marks a DNS name absolute, so `access.test.` is
/// compared as the same authority as `access.test` and cannot bypass the guard.
/// The secure and plaintext sets each cover both HTTP and WebSocket schemes, so
/// an `https://` Access origin replaced by a same-authority `ws://` invitation
/// endpoint (or a `wss://` origin replaced by `http://`) is a downgrade too;
/// callers that compare same-family pairs (`http`/`https` or `ws`/`wss`) see
/// exactly the same results as before.
/// The grammar never rewrites a scheme on its own: a caller that replaces a
/// bound Access origin checks this first and refuses with
/// [`EndpointError::InsecureDowngrade`].
pub fn downgrade_conflict(attempted: &Url, bound: &Url) -> bool {
    let scheme_downgrade = is_secure_transport_scheme(bound.scheme())
        && is_plaintext_transport_scheme(attempted.scheme());
    if !scheme_downgrade {
        return false;
    }
    let (Some(bound_host), Some(attempted_host)) = (bound.host_str(), attempted.host_str()) else {
        return false;
    };
    let same_or_default_port = bound.port_or_known_default() == attempted.port_or_known_default()
        || (bound.port_or_known_default() == Some(443)
            && attempted.port_or_known_default() == Some(80));
    same_authority_host(bound_host, attempted_host) && same_or_default_port
}

fn is_secure_transport_scheme(scheme: &str) -> bool {
    matches!(scheme, "https" | "wss")
}

fn is_plaintext_transport_scheme(scheme: &str) -> bool {
    matches!(scheme, "http" | "ws")
}

/// Whether two URL host spellings name the same authority.
///
/// A single trailing dot marks a DNS name absolute (`access.test.`), so it is
/// the same authority as the dotless spelling: a downgrade guard must not treat
/// `https://access.test` -> `http://access.test.` as a different server, and an
/// identity check must not treat a same-server route or invitation as a
/// different one. IPv4 addresses are already canonicalized by the URL parser,
/// and the comparison stays ASCII case-insensitive.
fn same_authority_host(left: &str, right: &str) -> bool {
    let left = left.strip_suffix('.').unwrap_or(left);
    let right = right.strip_suffix('.').unwrap_or(right);
    left.eq_ignore_ascii_case(right)
}

/// Scheme, authority (DNS-equivalent host plus effective port) identity.
///
/// Callers only pass URLs that already passed [`validate_http_url`], so the
/// host is present and the scheme is HTTP(S) or WebSocket; `port_or_known_default`
/// therefore compares the effective port rather than the spelling.
fn same_authority(left: &Url, right: &Url) -> bool {
    let (Some(left_host), Some(right_host)) = (left.host_str(), right.host_str()) else {
        return false;
    };
    left.scheme() == right.scheme()
        && same_authority_host(left_host, right_host)
        && left.port_or_known_default() == right.port_or_known_default()
}

fn comparable_origin(value: &str) -> Option<Url> {
    let url = comparable_endpoint(value)?;
    matches!(url.scheme(), "http" | "https").then_some(url)
}

/// Parse one raw endpoint for identity comparison.
///
/// The raw spelling must be a fully explicit HTTP(S) endpoint. `Url::parse`
/// alone would normalize userinfo, backslashes and an empty port away, letting
/// one caller compare an endpoint it never validated against another.
fn comparable_endpoint(value: &str) -> Option<Url> {
    if raw_authority_has_empty_port(value) {
        return None;
    }
    let url = parse_raw(value).ok()?;
    validate_http_url(&url).ok()?;
    Some(url)
}

/// Whether the raw authority spells its port as an empty value (`host:`).
///
/// The URL parser treats that as the scheme's default port, so [`parse_raw`]
/// rejects the spelling and identity checks keep rejecting it instead of
/// silently equating it with the same host written without a port.
fn raw_authority_has_empty_port(value: &str) -> bool {
    let Some((_, rest)) = value.split_once("://") else {
        return false;
    };
    let authority = rest.split(['/', '?', '#']).next().unwrap_or_default();
    // A bracketed IPv6 host ends with `]`; only a trailing colon after it (or
    // after a domain/IPv4 host) is an empty port.
    match authority.rsplit_once(':') {
        Some((_, port)) => port.is_empty(),
        None => false,
    }
}

/// Whether two WebSocket endpoint spellings resolve to the same endpoint.
///
/// Both sides are validated and normalized ([`normalized_websocket_url`]) so
/// `ws`/`http`, `wss`/`https`, a missing default path and a missing port do not
/// look like different endpoints. Host comparison is DNS-equivalent (ASCII case
/// and a single absolute-name trailing dot, like [`same_origin`]). Invalid raw
/// inputs (userinfo, backslash authority, empty or unusable port, non-loopback
/// plaintext) return `false` instead of falling back to exact string equality.
pub fn same_websocket_endpoint(left: &str, right: &str) -> bool {
    match (
        comparable_websocket_endpoint(left),
        comparable_websocket_endpoint(right),
    ) {
        (Some(left), Some(right)) => same_authority(&left, &right),
        _ => false,
    }
}

fn comparable_websocket_endpoint(value: &str) -> Option<Url> {
    if raw_authority_has_empty_port(value) {
        return None;
    }
    normalized_websocket_url(value).ok()
}

/// Join literal path segments onto an already validated origin.
///
/// Every byte outside RFC 3986's unreserved set is percent-encoded so a
/// separator, `?`, `#` or other special byte inside an identifier cannot
/// truncate the path or introduce a query/fragment.
///
/// Callers must still pass identifiers that are path-safe: a segment that is
/// exactly `.` or `..` is left as a dot segment and URL resolution removes or
/// rewrites it. The shared routing rules (`proto/v1/WIRE.md`: `PathSafe`)
/// reject both values before they reach this helper.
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
    fn raw_authority_requires_the_scheme_delimiter_at_the_leading_prefix() {
        // A later `://` in a path, query or fragment must not stand in for the
        // explicit `scheme://` authority. Otherwise the raw check inspects
        // `decoy.example` while `Url::parse` resolves `evil.example`.
        for value in [
            "https:evil.example/path://decoy.example",
            "https:evil.example?x=https://decoy.example",
            "https:evil.example#https://decoy.example",
            "https:evil.example\\@decoy.example/path://decoy.example",
            "ws:relay.example.test:8443/path://decoy.example",
            "mailto:user?x=https://decoy.example",
            "foo:bar://decoy.example",
        ] {
            assert!(
                !has_explicit_authority(value),
                "accepted a later authority delimiter as the scheme prefix: {value:?}"
            );
            assert!(
                parse_raw(value).is_err(),
                "parsed a value without a leading scheme prefix: {value:?}"
            );
        }
        // The same ambiguous spellings cannot reach the openable, origin or
        // WebSocket grammars either.
        for value in [
            "https:evil.example/path://decoy.example",
            "https:evil.example\\@decoy.example/path://decoy.example",
        ] {
            assert!(parse_http_endpoint(value, LoopbackHttp::Aliases).is_err());
            assert!(parse_origin(value).is_err());
        }
        assert!(parse_websocket_url("ws:relay.example.test:8443/path://decoy.example").is_err());
        // A real leading scheme stays valid even when the path or query also
        // contains `://`.
        for value in [
            "https://example.test/path://not-authority",
            "https://example.test/?next=https://other.example",
            "git+ssh://host.example/repo",
        ] {
            assert!(
                parse_raw(value).is_ok(),
                "rejected a URL with a leading scheme prefix {value:?}"
            );
        }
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
            ("http://127.0.0.2:8080", LoopbackHttp::Aliases),
            ("http://127.0.0.3:18080", LoopbackHttp::Aliases),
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
        assert_eq!(
            validate_secure_http_url(
                &Url::parse("http://127.0.0.2:8080").unwrap(),
                LoopbackHttp::AddressOnly
            ),
            Err(EndpointError::Insecure)
        );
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
            websocket_from_access("http://127.0.0.1:8080/base")
                .unwrap()
                .as_str(),
            "ws://127.0.0.1:8080/v1/ws"
        );
        assert_eq!(
            websocket_from_access("https://access.test")
                .unwrap()
                .as_str(),
            "wss://access.test/v1/ws"
        );
        // A relay endpoint keeps its own path but must be a WebSocket scheme.
        assert_eq!(
            parse_websocket_url("wss://relay.example.test:8443/v1/ws")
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
            "ws://relay.example.test:8443/v1/ws",
        ] {
            assert!(
                parse_websocket_url(rejected).is_err(),
                "accepted invalid WebSocket endpoint {rejected:?}"
            );
        }
        assert!(websocket_from_access("ftp://access.test").is_err());
    }

    #[test]
    fn plaintext_websockets_require_the_loopback_policy() {
        // Only `wss://` is accepted outside loopback.
        for accepted in [
            "wss://access.test/v1/ws",
            "WSS://Access.Test/v1/ws",
            "ws://127.0.0.1:8080/v1/ws",
            "ws://127.0.0.2:8080/v1/ws",
            "ws://127.0.0.3:18080/v1/ws",
            "ws://localhost:8080/v1/ws",
            "ws://[::1]:8080/v1/ws",
        ] {
            assert!(
                parse_websocket_url(accepted).is_ok(),
                "rejected valid WebSocket endpoint {accepted:?}"
            );
        }
        for rejected in [
            "ws://access.test/v1/ws",
            "WS://Access.Test/v1/ws",
            "ws://relay.example.test:8443/v1/ws",
            "ws://192.168.1.20:8080/v1/ws",
            "ws://10.0.0.1/v1/ws",
            "ws://128.0.0.1/v1/ws",
            "ws://127.0.0.1.evil.example/v1/ws",
        ] {
            assert_eq!(
                parse_websocket_url(rejected),
                Err(EndpointError::Insecure),
                "accepted non-loopback plaintext WebSocket endpoint {rejected:?}"
            );
        }
        // The normalized grammar follows the same rule for its http/ws aliases.
        assert_eq!(
            normalized_websocket_url("http://access.test"),
            Err(EndpointError::Insecure)
        );
        assert_eq!(
            normalized_websocket_url("http://127.0.0.1:8080/some/path")
                .unwrap()
                .as_str(),
            "ws://127.0.0.1:8080/v1/ws"
        );
        assert_eq!(
            normalized_websocket_url("https://access.test"),
            Ok(Url::parse("wss://access.test/v1/ws").unwrap())
        );
        // Deriving the endpoint from an Access origin obeys the same policy.
        assert_eq!(
            websocket_from_access("http://access.test:8080/base"),
            Err(EndpointError::Insecure)
        );
        assert_eq!(
            websocket_from_access("http://127.0.0.1:8080/base")
                .unwrap()
                .as_str(),
            "ws://127.0.0.1:8080/v1/ws"
        );
        assert_eq!(
            websocket_from_access("https://access.test"),
            Ok(Url::parse("wss://access.test/v1/ws").unwrap())
        );
    }

    #[test]
    fn origin_and_websocket_equality_normalize_spellings() {
        assert!(same_origin("https://a.test", "https://a.test/"));
        assert!(same_origin("https://a.test:443", "https://a.test"));
        assert!(same_origin("HTTPS://A.Test", "https://a.test"));
        assert!(same_origin("https://a.test/base", "https://a.test"));
        assert!(same_origin(
            "https://127.0.0.3:8080",
            "https://127.0.0.3:8080/"
        ));
        assert!(!same_origin("https://a.test", "https://b.test"));
        assert!(!same_origin("https://a.test", "https://a.test:8443"));
        // A non-HTTP spelling is not an HTTP origin.
        assert!(!same_origin(
            "mailto:a@example.test",
            "mailto:b@example.test"
        ));
        assert!(!same_origin(
            "mailto:a@example.test",
            "mailto:a@example.test"
        ));
        assert!(same_websocket_endpoint(
            "wss://access.test",
            "wss://access.test/v1/ws"
        ));
        assert!(same_websocket_endpoint(
            "wss://access.test",
            "https://access.test"
        ));
        assert!(same_websocket_endpoint(
            "ws://127.0.0.2:8080/v1/ws",
            "ws://127.0.0.2:8080"
        ));
        assert!(!same_websocket_endpoint(
            "wss://access.test",
            "wss://other.test"
        ));
        // Invalid raw spellings are not equal to anything, not even themselves.
        assert!(!same_websocket_endpoint(
            "wss://access.test:0",
            "wss://access.test:0"
        ));
        assert!(!same_websocket_endpoint(
            "wss://access.test",
            "wss://access.test:8443"
        ));
    }

    #[test]
    fn dns_absolute_name_spelling_is_the_same_authority() {
        // RFC 1034: one trailing dot marks the name absolute, so `a.test.` and
        // `a.test` name the same server. Identity comparisons feed the pairing
        // preflight conflict check and route application, so the two spellings
        // must not look like different servers.
        for (left, right) in [
            ("https://a.test", "https://a.test."),
            ("https://a.test.", "HTTPS://A.TEST"),
            ("https://a.test.:8443", "https://a.test:8443"),
            ("https://a.test.", "https://a.test:443"),
        ] {
            assert!(
                same_origin(left, right),
                "{left} and {right} name the same authority"
            );
        }
        for (left, right) in [
            ("wss://access.test", "wss://access.test./v1/ws"),
            ("wss://ACCESS.test.", "wss://access.test/v1/ws"),
            ("wss://access.test.:8443/v1/ws", "wss://access.test:8443"),
            ("wss://access.test:443/v1/ws", "wss://access.test"),
        ] {
            assert!(
                same_websocket_endpoint(left, right),
                "{left} and {right} name the same endpoint"
            );
        }
        // The canonicalization must not collapse genuinely different hosts.
        for (left, right) in [
            ("https://a.test.", "https://a.test.evil"),
            ("https://a.test.", "https://a.test.."),
            ("https://a.test.", "https://b.test."),
            ("https://a.test.", "https://a.test:8443"),
            ("http://a.test.", "https://a.test"),
        ] {
            assert!(
                !same_origin(left, right),
                "{left} and {right} must stay different origins"
            );
        }
        for (left, right) in [
            ("wss://access.test.", "wss://access.test.evil"),
            ("wss://access.test.", "wss://access.test.."),
            ("wss://access.test.", "ws://access.test"),
        ] {
            assert!(
                !same_websocket_endpoint(left, right),
                "{left} and {right} must stay different endpoints"
            );
        }
    }

    #[test]
    fn equality_helpers_reject_invalid_raw_authorities() {
        // Userinfo, backslash-ambiguous authorities, empty ports and unusable
        // ports must not compare equal: a caller may pass an unvalidated value.
        for value in [
            "https://user@app.example.test",
            "https://user:pass@app.example.test",
            "https://app.example.test\\@evil.example",
            "https://\\app.example.test",
            "https://app.example.test:",
            "https://app.example.test:/path",
            "https://app.example.test:65536",
            "https:///app.example.test",
            "https://app.example.test\n",
        ] {
            assert!(
                !same_origin(value, value),
                "an invalid raw origin compared equal to itself: {value:?}"
            );
            assert!(
                !same_origin("https://app.example.test", value),
                "an invalid raw origin compared equal to a valid origin: {value:?}"
            );
        }
        for value in [
            "wss://user@access.test/v1/ws",
            "wss://user:pass@access.test/v1/ws",
            "wss://access.test\\@evil.example/v1/ws",
            "wss://\\access.test/v1/ws",
            "wss://access.test:/v1/ws",
            "wss://access.test:0/v1/ws",
            "wss://access.test:65536/v1/ws",
            "ws://access.test/v1/ws",
            "ws:///access.test/v1/ws",
        ] {
            assert!(
                !same_websocket_endpoint(value, value),
                "an invalid raw endpoint compared equal to itself: {value:?}"
            );
            assert!(
                !same_websocket_endpoint("wss://access.test/v1/ws", value),
                "an invalid raw endpoint compared equal to a valid endpoint: {value:?}"
            );
        }
    }

    /// An empty port (`host:`) is not a valid endpoint spelling: URL parsing
    /// silently treats it as the scheme's default port, so the parse boundary
    /// must reject it the same way identity comparisons already do. Otherwise a
    /// value accepted by `parse_origin`/`parse_websocket_url` (and stored or
    /// echoed back) is not reflexive under `same_origin`/
    /// `same_websocket_endpoint`.
    #[test]
    fn empty_port_spellings_are_rejected_by_parsers_like_identity_helpers() {
        for value in [
            "https://example.test:",
            "https://example.test:/path",
            "https://example.test:?x=1",
            "http://127.0.0.1:",
            "https://[::1]:",
            "wss://relay.example.test:/v1/ws",
            "ws://127.0.0.1:/v1/ws",
        ] {
            assert_eq!(
                parse_raw(value),
                Err(EndpointError::InvalidPort),
                "parse_raw accepted an empty port: {value:?}"
            );
            assert_eq!(
                parse_origin(value),
                Err(EndpointError::InvalidPort),
                "parse_origin accepted an empty port: {value:?}"
            );
            assert_eq!(
                parse_websocket_url(value),
                Err(EndpointError::InvalidPort),
                "parse_websocket_url accepted an empty port: {value:?}"
            );
            assert_eq!(
                normalized_websocket_url(value),
                Err(EndpointError::InvalidPort),
                "normalized_websocket_url accepted an empty port: {value:?}"
            );
            assert_eq!(
                parse_http_endpoint(value, LoopbackHttp::Aliases),
                Err(EndpointError::InvalidPort),
                "parse_http_endpoint accepted an empty port: {value:?}"
            );
        }
        // Whatever the parsers accept must be reflexive under the identity
        // helpers; parsed values no longer include the rejected spellings.
        for value in [
            "https://example.test",
            "https://example.test:443",
            "https://example.test.:8443",
            "https://[::1]:8443",
            "http://127.0.0.1:8080",
            "wss://relay.example.test/v1/ws",
            "wss://relay.example.test:8443/v1/ws",
        ] {
            if parse_origin(value).is_ok() {
                assert!(
                    same_origin(value, value),
                    "parsed origin is not reflexive: {value:?}"
                );
            }
            if parse_websocket_url(value).is_ok() {
                assert!(
                    same_websocket_endpoint(value, value),
                    "parsed WebSocket endpoint is not reflexive: {value:?}"
                );
            }
        }
    }

    #[test]
    fn loopback_policy_covers_the_ipv4_loopback_range() {
        for host in ["127.0.0.1", "127.0.0.2", "127.0.0.3", "127.255.255.255"] {
            assert!(is_loopback_host(host), "rejected loopback host {host:?}");
            assert!(LoopbackHttp::Aliases.allows(host));
        }
        for host in ["localhost", "::1", "[::1]"] {
            assert!(is_loopback_host(host), "rejected loopback host {host:?}");
            assert!(LoopbackHttp::Aliases.allows(host));
        }
        for host in [
            "128.0.0.1",
            "127.0.0.1.evil.example",
            "localhost.evil.example",
            "[::2]",
            "example.test",
        ] {
            assert!(
                !is_loopback_host(host),
                "accepted non-loopback host {host:?}"
            );
            assert!(!LoopbackHttp::Aliases.allows(host));
        }
        // The desktop opener keeps its narrower 127.0.0.1-only policy.
        assert!(LoopbackHttp::AddressOnly.allows("127.0.0.1"));
        assert!(!LoopbackHttp::AddressOnly.allows("127.0.0.2"));
    }

    #[test]
    fn mapped_ipv6_loopback_stays_outside_the_documented_alias_set() {
        // The shared vector contract names `[::1]` only, so an IPv4-mapped
        // address is a deliberate fail-closed rejection for plaintext transport
        // even though the kernel loops it back; widening the policy needs a
        // contract change. Diagnostics still classify it as local.
        for host in ["[::ffff:127.0.0.1]", "[::ffff:7f00:1]", "::ffff:127.0.0.1"] {
            assert!(!is_loopback_host(host), "accepted mapped loopback {host:?}");
            assert!(!LoopbackHttp::Aliases.allows(host));
            assert!(
                is_local_network_host(host),
                "mapped loopback must stay a local-network diagnostic fact"
            );
        }
        // The plain HTTP policy therefore rejects the mapped spelling while the
        // documented `[::1]` alias stays accepted.
        assert_eq!(
            parse_http_endpoint("http://[::ffff:127.0.0.1]:8080", LoopbackHttp::Aliases),
            Err(EndpointError::Insecure)
        );
        assert!(parse_http_endpoint("http://[::1]:8080", LoopbackHttp::Aliases).is_ok());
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

    #[test]
    fn transport_policy_separates_cloud_from_self_hosted_plaintext() {
        // Strict HTTPS is the existing Cloud rule: only loopback may be plain.
        for (value, accepted) in [
            ("https://access.test", true),
            ("http://127.0.0.1:8080", true),
            ("http://192.168.1.20:8080", false),
            ("http://access.test", false),
        ] {
            let url = Url::parse(value).unwrap();
            assert_eq!(
                validate_secure_http_url_with_policy(&url, TransportSecurityPolicy::StrictHttps)
                    .is_ok(),
                accepted,
                "strict policy for {value:?}"
            );
        }
        // Standalone accepts plaintext on any host and never rewrites a scheme.
        for value in [
            "https://access.test",
            "http://192.168.1.20:8080",
            "http://access.test:8080",
        ] {
            assert!(
                validate_secure_http_url_with_policy(
                    &Url::parse(value).unwrap(),
                    TransportSecurityPolicy::StandaloneFlexible
                )
                .is_ok(),
                "flexible policy rejected {value:?}"
            );
        }
        assert!(parse_http_endpoint_with_policy(
            "http://home.test:8080",
            TransportSecurityPolicy::StandaloneFlexible
        )
        .is_ok());
        assert!(parse_http_endpoint_with_policy(
            "http://home.test:8080",
            TransportSecurityPolicy::StrictHttps
        )
        .is_err());
        assert!(parse_http_endpoint_with_policy(
            "ftp://home.test",
            TransportSecurityPolicy::StandaloneFlexible
        )
        .is_err());
        assert!(validate_origin_url_with_policy(
            &Url::parse("http://home.test:8080/?x=1").unwrap(),
            TransportSecurityPolicy::StandaloneFlexible
        )
        .is_err());
    }

    #[test]
    fn flexible_policy_derives_plaintext_websockets_without_rewriting() {
        assert_eq!(
            websocket_from_access_with_policy(
                "http://192.168.1.20:8080",
                TransportSecurityPolicy::StandaloneFlexible
            )
            .unwrap()
            .as_str(),
            "ws://192.168.1.20:8080/v1/ws"
        );
        assert_eq!(
            websocket_from_access_with_policy(
                "https://access.test",
                TransportSecurityPolicy::StandaloneFlexible
            )
            .unwrap()
            .as_str(),
            "wss://access.test/v1/ws"
        );
        assert_eq!(
            websocket_from_access_with_policy(
                "http://192.168.1.20:8080",
                TransportSecurityPolicy::StrictHttps
            ),
            Err(EndpointError::Insecure)
        );
        for (value, policy, accepted) in [
            (
                "ws://192.168.1.20:8080/v1/ws",
                TransportSecurityPolicy::StandaloneFlexible,
                true,
            ),
            (
                "ws://192.168.1.20:8080/v1/ws",
                TransportSecurityPolicy::StrictHttps,
                false,
            ),
            (
                "wss://access.test/v1/ws",
                TransportSecurityPolicy::StrictHttps,
                true,
            ),
        ] {
            assert_eq!(
                parse_websocket_url_with_policy(value, policy).is_ok(),
                accepted,
                "policy {policy:?} for {value:?}"
            );
        }
        assert_eq!(
            normalized_websocket_url_with_policy(
                "http://192.168.1.20:8080/some/path",
                TransportSecurityPolicy::StandaloneFlexible
            )
            .unwrap()
            .as_str(),
            "ws://192.168.1.20:8080/v1/ws"
        );
        assert_eq!(
            normalized_websocket_url_with_policy(
                "http://192.168.1.20:8080",
                TransportSecurityPolicy::StrictHttps
            ),
            Err(EndpointError::Insecure)
        );
    }

    #[test]
    fn downgrade_conflict_requires_the_same_authority() {
        let bound = Url::parse("https://access.test:8443").unwrap();
        let downgrade = Url::parse("http://access.test:8443").unwrap();
        let other_host = Url::parse("http://other.test:8443").unwrap();
        let other_port = Url::parse("http://access.test:9443").unwrap();
        let same_scheme = Url::parse("https://access.test:8443").unwrap();
        let default_ports = (
            Url::parse("https://access.test").unwrap(),
            Url::parse("http://access.test").unwrap(),
        );
        assert!(downgrade_conflict(&downgrade, &bound));
        assert!(!downgrade_conflict(&other_host, &bound));
        assert!(!downgrade_conflict(&other_port, &bound));
        assert!(!downgrade_conflict(&same_scheme, &bound));
        // An implicit scheme default port (https 443 -> http 80) on the same
        // host is the standard plaintext downgrade and must be refused.
        assert!(downgrade_conflict(&default_ports.1, &default_ports.0));
        // WebSocket wss:// -> ws:// on the same host is also a downgrade.
        let ws_bound = Url::parse("wss://access.test/v1/ws").unwrap();
        let ws_downgrade = Url::parse("ws://access.test/v1/ws").unwrap();
        assert!(downgrade_conflict(&ws_downgrade, &ws_bound));
        // A plaintext bound origin is never "downgraded" again.
        assert!(!downgrade_conflict(&downgrade, &downgrade));
    }

    #[test]
    fn downgrade_conflict_covers_cross_family_https_to_ws() {
        // Pairing compares an invitation's `ws=` endpoint against its
        // `access=` origin. An `https://` Access origin followed by a
        // same-authority plaintext `ws://` endpoint is a downgrade even when
        // both spell the same explicit port: the default-port pair was already
        // caught, but `:8443` (or `:443`) previously bypassed the guard and
        // was accepted by `parse_pairing_uri`.
        for (bound, attempted) in [
            ("https://access.test:8443", "ws://access.test:8443/v1/ws"),
            ("https://access.test:443", "ws://access.test:443/v1/ws"),
            ("https://access.test", "ws://access.test/v1/ws"),
            ("https://access.test.:8443", "ws://ACCESS.test:8443/v1/ws"),
            ("wss://access.test", "http://access.test"),
        ] {
            let bound = Url::parse(bound).unwrap();
            let attempted = Url::parse(attempted).unwrap();
            assert!(
                downgrade_conflict(&attempted, &bound),
                "{bound} -> {attempted} must be refused as a plaintext downgrade"
            );
        }
        // A secure replacement, a different authority, or two plaintext
        // endpoints are not downgrades of the bound secure origin.
        for (bound, attempted) in [
            ("https://access.test:8443", "ws://access.test:9443/v1/ws"),
            ("https://access.test:8443", "ws://other.test:8443/v1/ws"),
            ("https://access.test", "wss://access.test/v1/ws"),
            ("http://access.test:8443", "ws://access.test:8443/v1/ws"),
            ("wss://access.test", "https://access.test:443"),
        ] {
            let bound = Url::parse(bound).unwrap();
            let attempted = Url::parse(attempted).unwrap();
            assert!(
                !downgrade_conflict(&attempted, &bound),
                "{bound} -> {attempted} is not a downgrade"
            );
        }
    }

    #[test]
    fn downgrade_conflict_treats_an_absolute_dns_name_as_the_same_authority() {
        // RFC 1034: a single trailing dot marks the name absolute, so
        // `access.test.` names the same authority as `access.test`. Refusing
        // this pair keeps the https -> http guard from being bypassed by a
        // trailing-dot spelling (the guard must fail closed on a downgrade).
        for (bound, attempted) in [
            ("https://access.test", "http://access.test."),
            ("https://access.test.", "http://access.test"),
            ("https://access.test.:8443", "http://access.test:8443"),
            ("https://ACCESS.TEST.", "http://access.test:443"),
            ("wss://access.test.", "ws://access.test"),
        ] {
            assert!(
                downgrade_conflict(&Url::parse(attempted).unwrap(), &Url::parse(bound).unwrap()),
                "trailing-dot downgrade {bound} -> {attempted} was not detected"
            );
        }
        // The trailing dot must not collapse genuinely different names.
        for (bound, attempted) in [
            ("https://access.test", "http://access.test.evil"),
            ("https://access.test", "http://other.test."),
            ("https://access.test:8443", "http://access.test:9443"),
        ] {
            assert!(
                !downgrade_conflict(&Url::parse(attempted).unwrap(), &Url::parse(bound).unwrap()),
                "different authority {bound} -> {attempted} was called a downgrade"
            );
        }
    }

    #[test]
    fn local_network_hosts_cover_rfc1918_link_local_and_ula() {
        for host in [
            "localhost",
            "127.0.0.1",
            "127.0.0.2",
            "::1",
            "[::1]",
            "10.0.0.5",
            "10.255.255.254",
            "172.16.0.1",
            "172.31.255.255",
            "192.168.1.20",
            "169.254.10.1",
            "100.64.0.1",
            "100.127.255.255",
            "fd00::1",
            "fc00::1",
            "fe80::1",
            "macbook.local",
            "MacBook.Local",
        ] {
            assert!(
                is_local_network_host(host),
                "rejected local network host {host:?}"
            );
        }
        for host in [
            "access.test",
            "8.8.8.8",
            "1.1.1.1",
            "172.15.0.1",
            "172.32.0.1",
            "192.169.1.1",
            "128.0.0.1",
            "100.128.0.1",
            "2001:db8::1",
            "192.168.1.1.evil.example",
            "not-local.example",
        ] {
            assert!(
                !is_local_network_host(host),
                "accepted public host {host:?}"
            );
        }
    }

    /// A single trailing dot marks an RFC 1034 absolute DNS name, so
    /// `localhost.` and `macbook.local.` name the same local hosts as their
    /// dotless spellings. The URL parser keeps that dot on a DNS host (unlike
    /// a numeric IPv4 spelling, which it canonicalizes), so the diagnostic
    /// classifier must strip one dot exactly like `same_authority_host` does.
    /// `is_loopback_host` deliberately stays the literal plaintext-transport
    /// alias set: a trailing-dot loopback name is local for guidance but is
    /// still refused for plaintext transport (fail-closed).
    #[test]
    fn trailing_dot_dns_names_classify_like_their_dotless_spelling() {
        for host in [
            "localhost.",
            "LOCALHOST.",
            "macbook.local.",
            "MacBook.Local.",
        ] {
            assert!(
                is_local_network_host(host),
                "rejected trailing-dot local host {host:?}"
            );
        }
        for host in [
            "macbook.local..",
            "localhost..",
            "macbook.local.evil",
            "127.0.0.1.evil.",
        ] {
            assert!(
                !is_local_network_host(host),
                "accepted public host with a trailing-dot spelling {host:?}"
            );
        }
        // The URL parser keeps the absolute-name dot on a DNS host, so this is
        // the spelling the enrollment diagnostics and pairing preflight see.
        let dotted = Url::parse("http://macbook.local.:8080").unwrap();
        assert_eq!(dotted.host_str(), Some("macbook.local."));
        assert!(
            is_local_network_host(dotted.host_str().unwrap()),
            "the URL-preserved trailing dot must still classify as local"
        );
        // Same-authority identity already treats one trailing dot as equivalent.
        assert!(same_origin(
            "http://localhost:8080",
            "http://localhost.:8080"
        ));
        // Plaintext transport keeps the narrow literal alias set.
        assert!(!is_loopback_host("localhost."));
        assert!(!LoopbackHttp::Aliases.allows("localhost."));
        assert_eq!(
            parse_http_endpoint("http://localhost.:8080", LoopbackHttp::Aliases),
            Err(EndpointError::Insecure)
        );
    }

    /// The shared grammar's raw-input reject set is Rust's Unicode classes:
    /// `char::is_control()` (C0, DEL, C1) and `char::is_whitespace()` (Unicode
    /// White_Space). Format characters such as U+FEFF and U+200B are neither,
    /// so the URL parser percent-encodes them in paths instead. The desktop
    /// projections mirror this exact predicate; the shared vectors pin the
    /// observable acceptance cases across both sides.
    #[test]
    fn control_and_whitespace_follow_rust_unicode_classes() {
        for rejected in [
            "a\u{0000}b",
            "a\u{001f}b",
            "a\u{007f}b",
            "a\u{0080}b",
            "a\u{0085}b",
            "a\u{009f}b",
            "a\u{000b}b",
            "a\u{00a0}b",
            "a\u{1680}b",
            "a\u{2000}b",
            "a\u{2028}b",
            "a\u{3000}b",
        ] {
            assert!(
                contains_control_or_whitespace(rejected),
                "must reject control/whitespace character: {rejected:?}"
            );
        }
        for accepted in [
            "a\u{feff}b",
            "a\u{200b}b",
            "a\u{2060}b",
            "a\u{00ad}b",
            "a\u{180e}b",
        ] {
            assert!(
                !contains_control_or_whitespace(accepted),
                "must not classify a format character as control/whitespace: {accepted:?}"
            );
        }
        assert!(parse_raw("https://example.test/a\u{feff}b").is_ok());
        assert_eq!(
            parse_raw("https://example.test/a\u{0085}b"),
            Err(EndpointError::Control)
        );
        assert_eq!(
            parse_raw("https://example.test/a\u{0080}b"),
            Err(EndpointError::Control)
        );
    }
}
