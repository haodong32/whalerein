//! Standalone enrollment commands.
//!
//! One pasted enrollment code is parsed (never echoed back), checked with three
//! independent diagnostics, and only then persisted:
//!
//! 1. `transport` - the absolute origin answers HTTP and its TLS certificate is
//!    trusted (the deployment CA is used when the owner supplied one);
//! 2. `token` - the real `POST /v1/standalone/hosts/enroll` with the signed
//!    proof-of-possession transcript;
//! 3. `ws` - the real Host WebSocket handshake with the issued relay credential.
//!
//! Every failure maps to one code the shipped window knows how to explain, and
//! every message is display-safe: endpoints are allowed, credential material is
//! not.

use base64::engine::general_purpose::URL_SAFE_NO_PAD;
use base64::Engine as _;
use whalerein_hub::transport::standalone::{
    EnrollError, ProbeError, StandaloneClient, StandaloneEnrollRequest, WsProbeError,
};

use super::*;
use crate::service::{self, StandaloneServerConfig};

/// Parsed enrollment code handed from one command to the next.
struct ParsedEnrollment {
    access_origin: String,
    token: String,
}

impl std::fmt::Debug for ParsedEnrollment {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("ParsedEnrollment")
            .field("access_origin", &self.access_origin)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Decoded form of a `whalerein://enroll` URI.
#[derive(Serialize)]
#[serde(rename_all = "camelCase")]
pub struct EnrollUriInfo {
    pub access_origin: String,
    pub has_token: bool,
    pub is_insecure_http: bool,
    pub is_valid: bool,
}

/// One result card of the three-step enrollment diagnostic.
#[derive(Serialize, Debug, Clone, PartialEq, Eq)]
#[serde(rename_all = "camelCase")]
pub struct EnrollStepResult {
    pub id: &'static str,
    pub status: &'static str,
    pub code: Option<&'static str>,
    pub message: String,
}

/// Outcome of `enroll_standalone_server`.
#[derive(Serialize, Debug)]
#[serde(rename_all = "camelCase")]
pub struct EnrollResult {
    pub steps: Vec<EnrollStepResult>,
    pub server: Option<service::ServiceSettings>,
}

/// Parse the exact enrollment URI grammar:
/// `whalerein://enroll?v=1&access=<absolute origin>&token=<base64url 32 bytes>`.
///
/// The parser never normalizes a version it does not know, never accepts a
/// non-`http(s)` origin, and never returns the token through the command
/// boundary.
fn parse_enrollment_uri(raw: &str) -> Result<ParsedEnrollment, String> {
    let raw = raw.trim();
    if raw.is_empty() {
        return Err(
            "Paste the enrollment code printed by whalerein-access enroll-host.".to_string(),
        );
    }
    let uri =
        reqwest::Url::parse(raw).map_err(|_| "The enrollment code is not valid.".to_string())?;
    if uri.scheme() != "whalerein" || uri.host_str() != Some("enroll") {
        return Err("The enrollment code is not valid.".to_string());
    }
    let mut version = None;
    let mut access = None;
    let mut token = None;
    for (key, value) in uri.query_pairs() {
        match key.as_ref() {
            "v" => version = Some(value.into_owned()),
            "access" => access = Some(value.into_owned()),
            "token" => token = Some(value.into_owned()),
            _ => {}
        }
    }
    if version.as_deref() != Some("1") {
        return Err("The enrollment code version is not supported.".to_string());
    }
    let access_origin = service::validate_access_origin(access.as_deref().unwrap_or_default())?;
    let token = token.ok_or_else(|| "The enrollment code has no token.".to_string())?;
    let raw_token = URL_SAFE_NO_PAD
        .decode(token.as_bytes())
        .map_err(|_| "The enrollment code token is not valid.".to_string())?;
    if raw_token.len() != 32 {
        return Err("The enrollment code token is not valid.".to_string());
    }
    Ok(ParsedEnrollment {
        access_origin,
        token,
    })
}

fn step(
    id: &'static str,
    status: &'static str,
    code: Option<&'static str>,
    message: impl Into<String>,
) -> EnrollStepResult {
    EnrollStepResult {
        id,
        status,
        code,
        message: message.into(),
    }
}

fn skipped(id: &'static str, reason: &str) -> EnrollStepResult {
    step(id, "skipped", None, format!("Not run because {reason}."))
}

/// The host name inside one validated origin, for display copy and LAN checks.
fn origin_host(access_origin: &str) -> String {
    reqwest::Url::parse(access_origin)
        .ok()
        .and_then(|url| url.host_str().map(str::to_string))
        .unwrap_or_default()
}

/// Map a reachability failure into a UI code, distinguishing a local-network
/// timeout from a general connect failure.
fn transport_failure(error: ProbeError, host: &str) -> (&'static str, String) {
    match error {
        ProbeError::TlsUntrusted => (
            "tls_untrusted",
            format!("The certificate for {host} is not trusted. Import this server's CA certificate and try again."),
        ),
        ProbeError::Timeout if whalerein_endpoint::is_local_network_host(host) => (
            "lan_timeout",
            format!("{host} did not answer in time. If it is on your local network, check that this computer and the server share the same network."),
        ),
        ProbeError::Timeout => (
            "connect_timeout",
            format!("{host} did not answer in time. Check that the server is running and reachable."),
        ),
        ProbeError::ConnectFailed => (
            "connect_timeout",
            format!("Could not reach {host}. Check that the server is running and the address is correct."),
        ),
        ProbeError::TlsConfiguration => (
            "tls_untrusted",
            format!("The certificate configuration for {host} could not be built."),
        ),
    }
}

/// Map an enrollment failure into a UI code and display-safe copy.
fn token_failure(error: EnrollError, host: &str) -> (&'static str, String) {
    match error {
        EnrollError::TokenInvalid => (
            "token_invalid",
            "The enrollment code is not recognized. Generate a new one on the server with whalerein-access enroll-host.".to_string(),
        ),
        EnrollError::TokenExpired => (
            "token_expired",
            "The enrollment code expired. Generate a new one on the server with whalerein-access enroll-host.".to_string(),
        ),
        EnrollError::TokenUsed => (
            "token_used",
            "The enrollment code was already used. Generate a new one on the server with whalerein-access enroll-host.".to_string(),
        ),
        EnrollError::RateLimited => (
            "rate_limited",
            "The server is rate limiting enrollment attempts from this address. Wait a minute, then try again.".to_string(),
        ),
        EnrollError::InvalidRequest(message) => (
            "invalid_request",
            format!("The server rejected the enrollment request: {message}."),
        ),
        EnrollError::TlsUntrusted => (
            "tls_untrusted",
            format!("The certificate for {host} is not trusted. Import this server's CA certificate and try again."),
        ),
        EnrollError::Timeout if whalerein_endpoint::is_local_network_host(host) => (
            "lan_timeout",
            format!("{host} did not answer the enrollment request in time."),
        ),
        EnrollError::Timeout => (
            "connect_timeout",
            format!("{host} did not answer the enrollment request in time."),
        ),
        EnrollError::ConnectFailed => (
            "connect_timeout",
            format!("The connection to {host} dropped during enrollment. Try again."),
        ),
        EnrollError::ServerMismatch => (
            "server_mismatch",
            "The server returned a different self-hosted server identity than the enrollment code named.".to_string(),
        ),
        EnrollError::InsecureDowngrade => (
            "insecure_downgrade",
            "The server uses HTTPS but advertised a plaintext WebSocket relay.".to_string(),
        ),
        EnrollError::InvalidBody => (
            "invalid_request",
            "The server returned an enrollment response the Hub could not read.".to_string(),
        ),
        EnrollError::ServerError => (
            "invalid_request",
            "The server could not complete enrollment. Check its logs and try again.".to_string(),
        ),
    }
}

/// Map a WebSocket self-check failure into a UI code.
fn websocket_failure(error: WsProbeError, host: &str) -> (&'static str, String) {
    match error {
        WsProbeError::InvalidUrl => (
            "ws_upgrade_failed",
            "The server advertised a WebSocket address the Hub cannot dial.".to_string(),
        ),
        WsProbeError::TlsUntrusted => (
            "tls_untrusted",
            format!("The WebSocket certificate for {host} is not trusted."),
        ),
        WsProbeError::TlsFailed => (
            "tls_untrusted",
            format!("The TLS handshake with the {host} relay failed."),
        ),
        WsProbeError::Timeout if whalerein_endpoint::is_local_network_host(host) => (
            "lan_timeout",
            format!("The {host} relay did not answer the WebSocket handshake in time."),
        ),
        WsProbeError::Timeout => (
            "connect_timeout",
            format!("The {host} relay did not answer the WebSocket handshake in time."),
        ),
        WsProbeError::ConnectFailed => (
            "connect_timeout",
            format!("Could not reach the {host} relay for the WebSocket handshake."),
        ),
        WsProbeError::CredentialRejected => (
            "ws_upgrade_failed",
            "The server rejected the new Host credential during the WebSocket handshake.".to_string(),
        ),
        WsProbeError::UpgradeFailed => (
            "ws_upgrade_failed",
            "The server answered HTTP but did not complete the WebSocket handshake. Check that your reverse proxy forwards the Upgrade and Connection headers.".to_string(),
        ),
    }
}

#[tauri::command]
pub fn parse_standalone_enroll_uri(raw: String) -> EnrollUriInfo {
    match parse_enrollment_uri(&raw) {
        Ok(parsed) => EnrollUriInfo {
            is_insecure_http: parsed.access_origin.starts_with("http://"),
            access_origin: parsed.access_origin,
            has_token: true,
            is_valid: true,
        },
        Err(_) => EnrollUriInfo {
            access_origin: String::new(),
            has_token: false,
            is_insecure_http: false,
            is_valid: false,
        },
    }
}

#[tauri::command]
pub async fn enroll_standalone_server<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    enroll_uri: String,
    display_name: String,
    ca_pem: Option<String>,
) -> Result<EnrollResult, CommandError> {
    enroll_standalone_server_inner(app, state.inner(), enroll_uri, display_name, ca_pem).await
}

async fn enroll_standalone_server_inner<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: &AppState,
    enroll_uri: String,
    display_name: String,
    ca_pem: Option<String>,
) -> Result<EnrollResult, CommandError> {
    // The parsed code and the CA text are the only values that may carry a
    // secret; neither is stored in the diagnostics nor returned.
    let parsed = match parse_enrollment_uri(&enroll_uri) {
        Ok(parsed) => parsed,
        Err(message) => {
            return Ok(EnrollResult {
                steps: vec![
                    step("transport", "failed", Some("invalid_request"), message),
                    skipped("token", "the enrollment code could not be read"),
                    skipped("ws", "the enrollment code could not be read"),
                ],
                server: None,
            });
        }
    };
    // Validate the owner's input, then canonicalize once to the same trimmed
    // 64-byte budget the enrollment request sends to Access. Both the request
    // and the persisted profile use this exact canonical value so local windows
    // and the Host directory agree.
    let display_name = service::normalize_standalone_display_name(&display_name)?;
    let ca_pem = ca_pem
        .map(|value| value.trim().to_string())
        .filter(|value| !value.is_empty());
    if let Some(ca_pem) = &ca_pem {
        service::validate_ca_pem(ca_pem)?;
    }
    let host = origin_host(&parsed.access_origin);
    // A secure deployment must never be replaced by a plaintext address for the
    // same authority: the enrollment code is the last place this can be caught.
    if let Some(existing_origin) = state.bound_standalone_origin() {
        if let (Ok(bound), Ok(attempted)) = (
            reqwest::Url::parse(&existing_origin),
            reqwest::Url::parse(&parsed.access_origin),
        ) {
            if whalerein_endpoint::downgrade_conflict(&attempted, &bound) {
                return Ok(EnrollResult {
                    steps: vec![
                        step(
                            "transport",
                            "failed",
                            Some("insecure_downgrade"),
                            "This Hub is already bound to an HTTPS server. A plain HTTP address for the same host is refused so the connection is never silently downgraded.",
                        ),
                        skipped("token", "the server address was refused"),
                        skipped("ws", "the server address was refused"),
                    ],
                    server: None,
                });
            }
        }
    }
    let ca_bytes = ca_pem.as_ref().map(|value| value.as_bytes().to_vec());

    // Step 1: absolute URL, reachability and certificate trust.
    let client = match StandaloneClient::new(parsed.access_origin.clone(), ca_bytes.clone()) {
        Ok(client) => client,
        Err(error) => {
            let (code, message) = transport_failure(error, &host);
            return Ok(EnrollResult {
                steps: vec![
                    step("transport", "failed", Some(code), message),
                    skipped("token", "the server address could not be checked"),
                    skipped("ws", "the server address could not be checked"),
                ],
                server: None,
            });
        }
    };
    let status = match client.probe().await {
        Ok(status) => status,
        Err(error) => {
            let (code, message) = transport_failure(error, &host);
            return Ok(EnrollResult {
                steps: vec![
                    step("transport", "failed", Some(code), message),
                    skipped("token", "the server address could not be checked"),
                    skipped("ws", "the server address could not be checked"),
                ],
                server: None,
            });
        }
    };
    let transport_step = step(
        "transport",
        "ok",
        None,
        format!("Reached {host} (HTTP {status})."),
    );

    // Step 2: redeem the token with the signed proof of possession.
    let identity = state
        .identity()
        .ok_or_else(|| CommandError::from("The Host identity is unavailable."))?;
    let runtime = state.runtime()?;
    let request = StandaloneEnrollRequest {
        token: parsed.token,
        host_id: runtime.installation_id(),
        // Already canonical (normalized, wire-clamped and boundary-trimmed), so
        // Access receives the same value the profile persists below.
        display_name: display_name.clone(),
        os_family: service::os_family().to_string(),
    };
    let outcome = match client.enroll(&request, &identity).await {
        Ok(outcome) => outcome,
        Err(error) => {
            let (code, message) = token_failure(error, &host);
            return Ok(EnrollResult {
                steps: vec![
                    transport_step,
                    step("token", "failed", Some(code), message),
                    skipped("ws", "the enrollment token was not redeemed"),
                ],
                server: None,
            });
        }
    };
    let token_step = step(
        "token",
        "ok",
        None,
        format!(
            "Registered this computer as host {} with {}.",
            outcome.host_id, outcome.access_origin
        ),
    );

    // Step 3: the real Host WebSocket handshake with the issued credential.
    let relay_host = origin_host(&outcome.ws_url);
    if let Err(error) = whalerein_hub::transport::standalone::probe_websocket(
        &outcome.ws_url,
        &outcome.host_id,
        &outcome.relay_credential,
        ca_bytes,
    )
    .await
    {
        let (code, message) = websocket_failure(error, &relay_host);
        return Ok(EnrollResult {
            steps: vec![
                transport_step,
                token_step,
                step("ws", "failed", Some(code), message),
            ],
            server: None,
        });
    }
    let ws_step = step(
        "ws",
        "ok",
        None,
        format!(
            "The relay at {} completed the WebSocket handshake.",
            outcome.ws_url
        ),
    );

    // Everything passed: persist the profile and start the journey. The
    // enrollment token is already consumed and is not part of the profile.
    let server = StandaloneServerConfig {
        access_origin: outcome.access_origin,
        ws_url: outcome.ws_url,
        host_id: outcome.host_id,
        display_name,
        authority_id: outcome.authority_id,
        relay_credential: outcome.relay_credential,
        ca_pem_path: None,
    };
    state
        .connect_standalone_server(app.clone(), server, ca_pem.as_deref())
        .await
        .map_err(|error| CommandError {
            code: "operation_failed",
            message: error,
        })?;
    notify_changed(&app);
    Ok(EnrollResult {
        steps: vec![transport_step, token_step, ws_step],
        server: Some(state.service_settings()),
    })
}

#[tauri::command]
pub async fn update_standalone_display_name<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
    name: String,
) -> Result<(), CommandError> {
    state
        .update_standalone_display_name(app, &name)
        .await
        .map_err(CommandError::from)
}

#[tauri::command]
pub async fn disconnect_standalone_server<R: tauri::Runtime>(
    app: tauri::AppHandle<R>,
    state: State<'_, AppState>,
) -> Result<(), CommandError> {
    state
        .disconnect_standalone_server(app)
        .await
        .map_err(CommandError::from)
}

#[cfg(test)]
mod tests {
    use super::*;
    use base64::engine::general_purpose::URL_SAFE_NO_PAD;
    use tokio::io::AsyncReadExt as _;

    fn uri(access: &str, token: &str) -> String {
        format!(
            "whalerein://enroll?v=1&access={}&token={}",
            urlencode(access),
            urlencode(token)
        )
    }

    fn urlencode(value: &str) -> String {
        percent_encode(value)
    }

    /// Minimal percent-encoder matching `url::form_urlencoded` for the small
    /// character set an origin and a base64url token contain.
    fn percent_encode(value: &str) -> String {
        let mut encoded = String::new();
        for byte in value.bytes() {
            match byte {
                b'A'..=b'Z' | b'a'..=b'z' | b'0'..=b'9' | b'-' | b'.' | b'_' | b'~' => {
                    encoded.push(byte as char)
                }
                _ => encoded.push_str(&format!("%{byte:02X}")),
            }
        }
        encoded
    }

    fn token() -> String {
        URL_SAFE_NO_PAD.encode([3u8; 32])
    }

    #[test]
    fn the_enroll_uri_parser_accepts_the_documented_shape() {
        let parsed = parse_enrollment_uri(&uri("http://192.168.1.20:8080", &token())).unwrap();
        assert_eq!(parsed.access_origin, "http://192.168.1.20:8080");
        assert_eq!(parsed.token, token());
        let info = parse_standalone_enroll_uri(uri("https://access.example.test/", &token()));
        assert!(info.is_valid);
        assert!(info.has_token);
        assert!(!info.is_insecure_http);
        assert_eq!(info.access_origin, "https://access.example.test");
    }

    #[test]
    fn the_enroll_uri_parser_never_echoes_the_token_or_accepts_bad_shapes() {
        let info = parse_standalone_enroll_uri(uri("https://access.example.test", &token()));
        assert_eq!(info.access_origin, "https://access.example.test");
        for (raw, expected) in [
            (
                String::new(),
                "Paste the enrollment code printed by whalerein-access enroll-host.",
            ),
            (
                "whalerein://pair?v=1".to_string(),
                "The enrollment code is not valid.",
            ),
            (
                "whalerein://enroll?v=2&access=https%3A%2F%2Faccess.example.test&token=x"
                    .to_string(),
                "The enrollment code version is not supported.",
            ),
            (
                format!(
                    "whalerein://enroll?v=1&access={}",
                    urlencode("https://access.example.test")
                ),
                "The enrollment code has no token.",
            ),
            (
                format!(
                    "whalerein://enroll?v=1&access={}&token=not-base64",
                    urlencode("https://access.example.test")
                ),
                "The enrollment code token is not valid.",
            ),
            (
                format!(
                    "whalerein://enroll?v=1&access={}&token={}",
                    urlencode("https://access.example.test"),
                    URL_SAFE_NO_PAD.encode([1u8; 31])
                ),
                "The enrollment code token is not valid.",
            ),
            (
                format!(
                    "whalerein://enroll?v=1&access={}&token={}",
                    urlencode("ftp://access.example.test"),
                    token()
                ),
                "The server address must start with http:// or https://.",
            ),
        ] {
            assert_eq!(
                parse_enrollment_uri(&raw).unwrap_err(),
                expected,
                "raw {raw}"
            );
        }
        let invalid = parse_standalone_enroll_uri("whalerein://pair?v=1".to_string());
        assert!(!invalid.is_valid);
        assert!(!invalid.has_token);
        assert_eq!(invalid.access_origin, "");
    }

    /// The native parser defines the enrollment-code contract the browser mock
    /// must mirror: Rust `str::trim` removes Unicode White_Space (U+0085, NBSP)
    /// but not U+FEFF; the URL grammar ignores a fragment, an extra path and
    /// userinfo on the non-special `whalerein` scheme, keeps host case (so only
    /// lowercase `enroll` matches), and takes the last duplicate query pair.
    #[test]
    fn the_enroll_uri_parser_follows_rust_trim_url_and_query_rules() {
        let base = uri("https://access.example.test", &token());
        assert_eq!(
            parse_enrollment_uri(&format!("\u{0085}{base}\u{0085}"))
                .unwrap()
                .access_origin,
            "https://access.example.test"
        );
        assert_eq!(
            parse_enrollment_uri(&format!("  {base}  "))
                .unwrap()
                .access_origin,
            "https://access.example.test"
        );
        // U+FEFF is not Rust whitespace: leading it breaks the scheme and a
        // trailing one becomes part of the token.
        assert_eq!(
            parse_enrollment_uri(&format!("\u{FEFF}{base}")).unwrap_err(),
            "The enrollment code is not valid."
        );
        assert_eq!(
            parse_enrollment_uri(&format!("{base}\u{FEFF}")).unwrap_err(),
            "The enrollment code token is not valid."
        );
        // Fragments, extra path and userinfo are ignored by the URI parser; the
        // host comparison stays case-sensitive for a non-special scheme.
        assert_eq!(
            parse_enrollment_uri(&format!("{base}#ignored"))
                .unwrap()
                .access_origin,
            "https://access.example.test"
        );
        assert!(parse_enrollment_uri(&format!(
            "whalerein://enroll/extra?v=1&access={}&token={}",
            urlencode("https://access.example.test"),
            token()
        ))
        .is_ok());
        assert!(parse_enrollment_uri(&format!(
            "whalerein://user@enroll?v=1&access={}&token={}",
            urlencode("https://access.example.test"),
            token()
        ))
        .is_ok());
        assert!(parse_enrollment_uri(&format!(
            "WHALEREIN://enroll?v=1&access={}&token={}",
            urlencode("https://access.example.test"),
            token()
        ))
        .is_ok());
        assert_eq!(
            parse_enrollment_uri(&format!(
                "WHALEREIN://ENROLL?v=1&access={}&token={}",
                urlencode("https://access.example.test"),
                token()
            ))
            .unwrap_err(),
            "The enrollment code is not valid."
        );
        // Query pairs are last-wins, like `Url::query_pairs`.
        assert_eq!(
            parse_enrollment_uri(&format!("{base}&v=2")).unwrap_err(),
            "The enrollment code version is not supported."
        );
        assert!(parse_enrollment_uri(&format!(
            "whalerein://enroll?v=2&v=1&access={}&token={}",
            urlencode("https://access.example.test"),
            token()
        ))
        .is_ok());
        assert_eq!(
            parse_enrollment_uri(&format!(
                "{base}&access={}",
                urlencode("https://access.example.test?x=1")
            ))
            .unwrap_err(),
            "The server address must not include a query or fragment."
        );
        // A non-canonical final Base64URL symbol (nonzero trailing bits) is
        // refused by `URL_SAFE_NO_PAD`; the shape match alone would accept it.
        let non_canonical = format!("{}B", "A".repeat(42));
        assert_eq!(
            parse_enrollment_uri(&uri("https://access.example.test", &non_canonical)).unwrap_err(),
            "The enrollment code token is not valid."
        );
    }

    /// The URL parser keeps an RFC 1034 absolute-name dot on a DNS host, so a
    /// pasted `http://macbook.local.:8080` enrollment code reaches the timeout
    /// classifier as `macbook.local.`. That names the same local host as the
    /// dotless spelling and must get the local-network guidance rather than the
    /// generic connect timeout.
    #[test]
    fn local_network_timeouts_treat_a_trailing_dot_dns_name_as_the_same_host() {
        for access in ["http://macbook.local.:8080", "http://localhost.:8080"] {
            let parsed = parse_enrollment_uri(&uri(access, &token())).unwrap();
            assert_eq!(parsed.access_origin, access);
            let host = origin_host(&parsed.access_origin);
            assert!(
                host.ends_with('.'),
                "the URL parser dropped the dot: {host:?}"
            );
            let (code, message) = transport_failure(ProbeError::Timeout, &host);
            assert_eq!(code, "lan_timeout", "{access} -> {message}");
            assert!(message.contains(&host), "{message}");
        }
    }

    #[test]
    fn every_failure_maps_to_a_stable_code_and_display_safe_copy() {
        let transport_cases = [
            (
                ProbeError::TlsUntrusted,
                "access.example.test",
                "tls_untrusted",
            ),
            (ProbeError::Timeout, "192.168.1.20", "lan_timeout"),
            (
                ProbeError::Timeout,
                "access.example.test",
                "connect_timeout",
            ),
            (ProbeError::ConnectFailed, "192.168.1.20", "connect_timeout"),
            (
                ProbeError::TlsConfiguration,
                "access.example.test",
                "tls_untrusted",
            ),
        ];
        for (error, host, code) in transport_cases {
            let (mapped, message) = transport_failure(error, host);
            assert_eq!(mapped, code);
            assert!(message.contains(host), "{message}");
            assert!(!message.contains("secret"), "{message}");
        }

        let token_cases = [
            (EnrollError::TokenInvalid, "token_invalid"),
            (EnrollError::TokenExpired, "token_expired"),
            (EnrollError::TokenUsed, "token_used"),
            (EnrollError::RateLimited, "rate_limited"),
            (
                EnrollError::InvalidRequest("hostId is not a routable host id".to_string()),
                "invalid_request",
            ),
            (EnrollError::TlsUntrusted, "tls_untrusted"),
            (EnrollError::Timeout, "connect_timeout"),
            (EnrollError::ConnectFailed, "connect_timeout"),
            (EnrollError::ServerMismatch, "server_mismatch"),
            (EnrollError::InsecureDowngrade, "insecure_downgrade"),
            (EnrollError::InvalidBody, "invalid_request"),
            (EnrollError::ServerError, "invalid_request"),
        ];
        for (error, code) in token_cases {
            let (mapped, message) = token_failure(error, "access.example.test");
            assert_eq!(mapped, code);
            assert!(!message.contains("secret"), "{message}");
        }
        let (code, message) = token_failure(EnrollError::Timeout, "192.168.1.20");
        assert_eq!(code, "lan_timeout");
        assert!(!message.contains("secret"));

        let ws_cases = [
            (WsProbeError::InvalidUrl, "ws_upgrade_failed"),
            (WsProbeError::TlsUntrusted, "tls_untrusted"),
            (WsProbeError::TlsFailed, "tls_untrusted"),
            (WsProbeError::Timeout, "connect_timeout"),
            (WsProbeError::ConnectFailed, "connect_timeout"),
            (WsProbeError::CredentialRejected, "ws_upgrade_failed"),
            (WsProbeError::UpgradeFailed, "ws_upgrade_failed"),
        ];
        for (error, code) in ws_cases {
            let (mapped, message) = websocket_failure(error, "access.example.test");
            assert_eq!(mapped, code);
            assert!(!message.contains("secret"), "{message}");
        }
        let (code, message) = websocket_failure(WsProbeError::Timeout, "192.168.1.20");
        assert_eq!(code, "lan_timeout");
        assert!(!message.contains("secret"));
    }

    #[test]
    fn the_step_constructor_keeps_the_three_fixed_ids_and_statuses() {
        let ok = step("transport", "ok", None, "Reached.");
        assert_eq!(ok.id, "transport");
        assert_eq!(ok.status, "ok");
        assert_eq!(ok.code, None);
        let skipped = skipped("ws", "the token was not redeemed");
        assert_eq!(skipped.id, "ws");
        assert_eq!(skipped.status, "skipped");
        assert_eq!(
            skipped.message,
            "Not run because the token was not redeemed."
        );
        assert!(serde_json::to_value(&ok).unwrap()["code"].is_null());
    }

    /// Serve `/healthz` and the enrollment submission from one fake Access node.
    ///
    /// Returns the Access origin; the enrollment response echoes it and carries
    /// the derived authority id, so the Hub's identity checks pass.
    async fn fake_access(
        ws_url: String,
        host_id: &'static str,
        rejection: Option<(u16, &'static str)>,
    ) -> (String, tokio::task::JoinHandle<(String, String)>) {
        use tokio::io::AsyncWriteExt as _;
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        let response_origin = origin.clone();
        let handle = tokio::spawn(async move {
            let mut seen = Vec::new();
            for _ in 0..2 {
                let (mut stream, _) = listener.accept().await.unwrap();
                let request = crate::test_support::http::read_http_request(&mut stream)
                    .await
                    .expect("complete Access request");
                let request = String::from_utf8_lossy(&request).to_string();
                seen.push(request.clone());
                let path = request.lines().next().unwrap_or_default();
                let (status, body) = if let Some((status, body)) = rejection {
                    (status, body.to_string())
                } else if path.starts_with("GET /healthz") {
                    (200, "{}".to_string())
                } else {
                    let authority =
                        whalerein_hub::authority::standalone_authority_id(&response_origin);
                    (
                        200,
                        format!(
                            r#"{{"hostId":"{host_id}","accessOrigin":"{response_origin}","wsUrl":"{ws_url}","authorityId":"{authority}","relayCredential":"{}"}}"#,
                            URL_SAFE_NO_PAD.encode([5u8; 32])
                        ),
                    )
                };
                let response = format!(
                    "HTTP/1.1 {status} X\r\ncontent-type: application/json\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                    body.len()
                );
                stream.write_all(response.as_bytes()).await.unwrap();
                let _ = stream.shutdown().await;
            }
            (seen[0].clone(), seen[1].clone())
        });
        (origin, handle)
    }

    /// Minimal RFC 6455 server that completes the Host handshake.
    #[allow(clippy::result_large_err)]
    async fn fake_relay() -> (u16, tokio::task::JoinHandle<()>) {
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                |_request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                 mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static("whalerein.v1"),
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let _ = socket.close(None).await;
        });
        (port, handle)
    }

    #[tokio::test]
    async fn the_three_step_enrollment_persists_the_profile_and_projects_the_server() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let (relay_port, relay) = fake_relay().await;
        let (origin, access) = fake_access(
            format!("ws://127.0.0.1:{relay_port}/v1/ws"),
            crate::test_support::INSTALLATION,
            None,
        )
        .await;
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode(&origin),
                token()
            ),
            "  Lab   Mac ".to_string(),
            None,
        )
        .await
        .expect("enrollment result");
        access.await.unwrap();
        relay.await.unwrap();

        let statuses: Vec<_> = enrollment
            .steps
            .iter()
            .map(|step| (step.id, step.status, step.code))
            .collect();
        assert_eq!(
            statuses,
            vec![
                ("transport", "ok", None),
                ("token", "ok", None),
                ("ws", "ok", None),
            ]
        );
        let server = enrollment.server.expect("persisted server");
        assert_eq!(server.mode, "standalone");
        let standalone = server.standalone.expect("standalone projection");
        assert_eq!(standalone.access_origin, origin);
        assert_eq!(standalone.display_name, "Lab Mac");
        assert_eq!(standalone.host_id, crate::test_support::INSTALLATION);
        assert!(!standalone.ca_configured);
        assert!(!server.legacy_standalone_relay);

        // The profile is persisted, but the one-time token never is.
        let persisted = std::fs::read_to_string(app.state_dir().join("service.json")).unwrap();
        assert!(!persisted.contains(&token()));
        let config = crate::service::load_config(&app.state_dir())
            .unwrap()
            .expect("persisted config");
        let profile = config.standalone().expect("persisted profile");
        assert_eq!(profile.ws_url, format!("ws://127.0.0.1:{relay_port}/v1/ws"));
        assert_eq!(profile.access_origin, origin);
        assert_eq!(profile.relay_credential.len(), 43);
    }

    /// Enrollment rejects over-64-byte names directly and keeps a valid 64-byte
    /// name identical across the Access request, persisted profile, local
    /// Settings projection and router directory.
    #[tokio::test]
    async fn standalone_enrollment_request_profile_and_directory_agree_on_wire_budget() {
        let (app, runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let over_budget = format!("{} b", "a".repeat(63));
        assert_eq!(over_budget.len(), 65);
        assert!(enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode("https://access.example.test"),
                token()
            ),
            over_budget,
            None,
        )
        .await
        .unwrap_err()
        .message
        .contains("at most 64 bytes"));

        let (relay_port, relay) = fake_relay().await;
        let (origin, access) = fake_access(
            format!("ws://127.0.0.1:{relay_port}/v1/ws"),
            crate::test_support::INSTALLATION,
            None,
        )
        .await;
        let canonical = "a".repeat(64);
        assert_eq!(
            service::normalize_standalone_display_name(&canonical).unwrap(),
            canonical,
        );

        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode(&origin),
                token()
            ),
            canonical.clone(),
            None,
        )
        .await
        .expect("enrollment result");
        let (healthz, enrollment_request) = access.await.unwrap();
        relay.await.unwrap();
        assert!(healthz.starts_with("GET /healthz"));
        let (_, body) = enrollment_request
            .split_once("\r\n\r\n")
            .expect("enrollment request has a body");
        let request: serde_json::Value =
            serde_json::from_str(body).expect("enrollment request JSON");
        assert_eq!(
            request["displayName"],
            serde_json::json!(canonical),
            "the enrollment request sent to Access must carry the trimmed canonical name"
        );
        assert_eq!(
            enrollment
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "ok", None),
                ("token", "ok", None),
                ("ws", "ok", None),
            ]
        );

        let server = enrollment.server.expect("persisted server");
        let standalone = server.standalone.expect("standalone projection");
        assert_eq!(standalone.display_name, canonical);
        let settings = state.service_settings();
        assert_eq!(
            settings
                .standalone
                .as_ref()
                .map(|server| server.display_name.as_str()),
            Some(canonical.as_str()),
            "local Settings must equal the enrollment request value"
        );
        assert_eq!(settings.host_name.as_deref(), Some(canonical.as_str()));
        let persisted = crate::service::load_config(&app.state_dir())
            .unwrap()
            .expect("persisted config");
        let profile = persisted.standalone().expect("persisted profile");
        assert_eq!(
            profile.display_name, canonical,
            "the persisted profile must equal the enrollment request value"
        );
        assert_eq!(
            crate::service::normalize_standalone_display_name(&profile.display_name).unwrap(),
            canonical,
            "re-canonicalizing the persisted name must be a fixed point"
        );
        let directory = runtime
            .router()
            .expect("composed Standalone router")
            .host_directory()
            .0;
        assert_eq!(
            directory, canonical,
            "the router directory must equal the enrollment request value"
        );
        assert_eq!(
            directory,
            directory.trim(),
            "HostReady trims the directory name; the value is already trimmed so its output is byte-identical"
        );
    }

    #[tokio::test]
    async fn a_rejected_token_stops_after_the_token_step() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let (origin, access) = fake_access(
            "ws://127.0.0.1:1/v1/ws".to_string(),
            crate::test_support::INSTALLATION,
            Some((401, r#"{"error":"token_invalid"}"#)),
        )
        .await;
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode(&origin),
                token()
            ),
            "Lab Mac".to_string(),
            None,
        )
        .await
        .expect("structured result");
        access.await.unwrap();
        assert_eq!(
            enrollment
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "ok", None),
                ("token", "failed", Some("token_invalid")),
                ("ws", "skipped", None),
            ]
        );
        assert!(enrollment.server.is_none());
        assert_eq!(state.service_settings().standalone, None);
        assert!(crate::service::load_config(&app.state_dir())
            .unwrap()
            .and_then(|config| config.standalone)
            .is_none());
    }

    #[tokio::test]
    async fn a_broken_websocket_upgrade_is_reported_after_a_successful_token_redeem() {
        use tokio::io::AsyncWriteExt as _;
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        // A TCP peer that answers plain HTTP: the reverse proxy dropped Upgrade.
        let listener = tokio::net::TcpListener::bind("127.0.0.1:0").await.unwrap();
        let relay_port = listener.local_addr().unwrap().port();
        let proxy = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await;
        });
        let (origin, access) = fake_access(
            format!("ws://127.0.0.1:{relay_port}/v1/ws"),
            crate::test_support::INSTALLATION,
            None,
        )
        .await;
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode(&origin),
                token()
            ),
            "Lab Mac".to_string(),
            None,
        )
        .await
        .expect("structured result");
        access.await.unwrap();
        proxy.await.unwrap();
        assert_eq!(
            enrollment
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "ok", None),
                ("token", "ok", None),
                ("ws", "failed", Some("ws_upgrade_failed")),
            ]
        );
        assert!(enrollment.server.is_none());
        // The token was consumed, so the Host was registered, but no profile is
        // persisted: the owner must mint a new code.
        assert_eq!(state.service_settings().standalone, None);
    }

    #[tokio::test]
    async fn an_invalid_code_or_ca_or_display_name_never_touches_the_network() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let invalid = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            "whalerein://pair?v=1".to_string(),
            "Lab Mac".to_string(),
            None,
        )
        .await
        .expect("structured result");
        assert_eq!(
            invalid
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "failed", Some("invalid_request")),
                ("token", "skipped", None),
                ("ws", "skipped", None),
            ]
        );
        assert!(invalid.server.is_none());

        let error = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode("http://192.168.1.20:8080"),
                token()
            ),
            "   ".to_string(),
            None,
        )
        .await
        .unwrap_err();
        assert_eq!(error.message, "Enter a display name.");

        let error = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode("http://192.168.1.20:8080"),
                token()
            ),
            "Lab Mac".to_string(),
            Some("not a pem".to_string()),
        )
        .await
        .unwrap_err();
        assert_eq!(
            error.message,
            "The CA certificate is not a PEM certificate bundle."
        );
        assert_eq!(state.service_settings().standalone, None);
    }

    #[tokio::test]
    async fn a_same_authority_scheme_downgrade_is_refused_before_dialing() {
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        crate::test_support::connect_profile(
            &app,
            crate::test_support::standalone_profile("wss://access.example.test:8443/v1/ws"),
        )
        .await
        .unwrap();
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode("http://access.example.test:8443"),
                token()
            ),
            "Lab Mac".to_string(),
            None,
        )
        .await
        .expect("structured result");
        assert_eq!(
            enrollment
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "failed", Some("insecure_downgrade")),
                ("token", "skipped", None),
                ("ws", "skipped", None),
            ]
        );
        // The existing secure binding is untouched.
        assert_eq!(
            state
                .service_settings()
                .standalone
                .map(|server| server.access_origin),
            Some("https://access.example.test:8443".to_string())
        );
    }

    #[tokio::test]
    async fn a_dormant_https_binding_still_refuses_a_plaintext_re_enrollment() {
        let app = crate::test_support::MockApp::new();
        let mut configured = crate::service::ServiceConfig {
            mode: crate::service::Mode::Cloud,
            ..crate::service::ServiceConfig::default()
        };
        configured.standalone = Some(crate::test_support::standalone_profile(
            "wss://access.example.test:8443/v1/ws",
        ));
        app.state()
            .set_service_runtime(crate::service::ServiceRuntime {
                data_dir: app.state_dir(),
                installation_id: crate::test_support::INSTALLATION.to_string(),
                host_name: Some("Test Hub".to_string()),
                fingerprint: Some("fingerprint".to_string()),
                configured,
                account: None,
                enrolled: false,
                config_error: None,
                error: None,
            });
        let _runtime = crate::test_support::start_runtime(&app).await;
        let state = app.state();
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            format!(
                "whalerein://enroll?v=1&access={}&token={}",
                percent_encode("http://access.example.test:8443"),
                token()
            ),
            "Lab Mac".to_string(),
            None,
        )
        .await
        .expect("structured result");
        assert_eq!(
            enrollment
                .steps
                .iter()
                .map(|step| (step.id, step.status, step.code))
                .collect::<Vec<_>>(),
            vec![
                ("transport", "failed", Some("insecure_downgrade")),
                ("token", "skipped", None),
                ("ws", "skipped", None),
            ]
        );
        // The dormant Cloud-mode binding is unchanged.
        assert_eq!(state.service_settings().mode, "cloud");
        assert_eq!(
            state.bound_standalone_origin(),
            Some("https://access.example.test:8443".to_string())
        );
    }

    /// Real end-to-end smoke against a locally built Access standalone server.
    ///
    /// Run it explicitly after `whalerein-access enroll-host` minted a code and
    /// the server is running in standalone mode:
    ///
    /// ```sh
    /// WHALEREIN_TEST_ENROLL_URI='whalerein://enroll?...' \
    /// WHALEREIN_TEST_ACCESS_ADMIN='http://127.0.0.1:18081' \
    /// WHALEREIN_TEST_ACCESS_ADMIN_TOKEN='...' \
    /// cargo test -p whalerein-hub-app --lib -- --ignored standalone_access_smoke --nocapture
    /// ```
    #[tokio::test]
    #[ignore = "requires a locally built Access standalone server and one of its enrollment codes"]
    async fn standalone_access_smoke() {
        let uri = std::env::var("WHALEREIN_TEST_ENROLL_URI").expect("enrollment code");
        let admin = std::env::var("WHALEREIN_TEST_ACCESS_ADMIN").expect("Access admin origin");
        let admin_token = std::env::var("WHALEREIN_TEST_ACCESS_ADMIN_TOKEN").expect("admin token");
        let (app, _runtime) = crate::test_support::standalone_app().await;
        let state = app.state();
        let enrollment = enroll_standalone_server_inner(
            app.handle(),
            state.inner(),
            uri,
            "Smoke Hub".to_string(),
            None,
        )
        .await
        .expect("structured result");
        for step in &enrollment.steps {
            assert_eq!(step.status, "ok", "{step:?}");
        }
        let server = enrollment.server.expect("persisted server");
        let standalone = server.standalone.expect("standalone projection");
        assert_eq!(standalone.host_id, crate::test_support::INSTALLATION);
        assert_eq!(standalone.display_name, "Smoke Hub");

        // Access must observe the Host online once the relay task connects.
        let http = reqwest::Client::new();
        let deadline = tokio::time::Instant::now() + tokio::time::Duration::from_secs(20);
        loop {
            let response = http
                .get(format!("{admin}/v1/standalone/hosts"))
                .bearer_auth(&admin_token)
                .send()
                .await
                .expect("admin hosts request");
            assert!(response.status().is_success());
            let value: serde_json::Value = response.json().await.expect("admin hosts body");
            let online = value["hosts"].as_array().into_iter().flatten().any(|host| {
                host["hostId"].as_str() == Some(crate::test_support::INSTALLATION)
                    && host["online"].as_bool() == Some(true)
            });
            if online {
                break;
            }
            assert!(
                tokio::time::Instant::now() < deadline,
                "the enrolled Host never appeared online in Access: {value}"
            );
            tokio::time::sleep(tokio::time::Duration::from_millis(250)).await;
        }

        state
            .disconnect_standalone_server(app.handle())
            .await
            .unwrap();
        assert!(state.service_settings().standalone.is_none());
    }

    #[test]
    fn the_enroll_result_wire_shape_matches_the_bridge_contract() {
        let result = EnrollResult {
            steps: vec![step("transport", "skipped", None, "not run")],
            server: None,
        };
        let value = serde_json::to_value(&result).unwrap();
        assert!(value["server"].is_null());
        assert_eq!(value["steps"][0]["id"], "transport");
    }
}
