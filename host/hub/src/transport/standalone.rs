//! Standalone Host enrollment and the three transport diagnostics behind it.
//!
//! A self-hosted Access node mints one short-lived enrollment code
//! (`whalerein://enroll?v=1&access=...&token=...`). The Desktop Hub redeems it
//! once with a proof of possession of its hybrid Host key and receives the
//! WebSocket endpoint plus the one-time Host relay credential. This module owns
//! the wire half of that exchange so both the enrollment command and its tests
//! use exactly one implementation of the signed transcript.
//!
//! Everything here is transport-only. Nothing logs, persists or returns an
//! enrollment token or relay credential through `Debug`; only the enrollment
//! command may hand the credential to the owner-only `service.json`.

use std::time::Duration;

use base64::engine::general_purpose::{STANDARD, URL_SAFE_NO_PAD};
use base64::Engine as _;
use serde::Deserialize;

use super::crypto::HostIdentity;

/// First line of the signed enrollment transcript, fixed by the Standalone
/// wire contract and mirrored by `services/access/internal/standalone`.
pub const ENROLL_TRANSCRIPT_PREFIX: &str = "whalerein/v1/standalone-host-enroll-v1";

/// Path of the public enrollment endpoint on the Access business listener.
pub const ENROLL_PATH: &str = "/v1/standalone/hosts/enroll";

/// Path probed first: the documented liveness route of every Access node.
pub const PROBE_PATH: &str = "/healthz";

/// Bound on the plain HTTP/TLS reachability probe.
pub const PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Bound on the enrollment submission.
pub const ENROLL_TIMEOUT: Duration = Duration::from_secs(10);
/// Bound on the WebSocket handshake self-check.
pub const WS_PROBE_TIMEOUT: Duration = Duration::from_secs(5);
/// Largest enrollment response body the Host accepts.
const MAX_ENROLL_BODY: usize = 64 * 1024;
/// Size of the relay credential Access issues (32 random bytes).
const RELAY_CREDENTIAL_BYTES: usize = 32;

/// The exact UTF-8 transcript a Hub signs during enrollment.
pub fn enroll_transcript(
    access_origin: &str,
    host_id: &str,
    fingerprint: &str,
    hybrid_public_key_standard_b64: &str,
    signed_at_unix_ms: i64,
) -> String {
    format!(
        "{ENROLL_TRANSCRIPT_PREFIX}\n|{access_origin}\n|{host_id}\n|{fingerprint}\n|{hybrid_public_key_standard_b64}\n|{signed_at_unix_ms}"
    )
}

/// One proof-of-possession enrollment submission.
#[derive(Clone)]
pub struct StandaloneEnrollRequest {
    /// Raw enrollment token (`base64url-nopad`). Never logged or persisted.
    pub token: String,
    pub host_id: String,
    pub display_name: String,
    pub os_family: String,
}

impl std::fmt::Debug for StandaloneEnrollRequest {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneEnrollRequest")
            .field("host_id", &self.host_id)
            .field("display_name", &self.display_name)
            .field("os_family", &self.os_family)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// The one-time enrollment result. The relay credential is presented to Access
/// as the WebSocket bearer secret and must never be logged or projected.
#[derive(Clone, PartialEq, Eq)]
pub struct StandaloneEnrollOutcome {
    pub host_id: String,
    pub access_origin: String,
    pub ws_url: String,
    pub authority_id: String,
    pub relay_credential: String,
}

impl std::fmt::Debug for StandaloneEnrollOutcome {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("StandaloneEnrollOutcome")
            .field("host_id", &self.host_id)
            .field("access_origin", &self.access_origin)
            .field("ws_url", &self.ws_url)
            .field("authority_id", &self.authority_id)
            .field("relay_credential", &"<redacted>")
            .finish()
    }
}

/// Typed enrollment failures. The display text is fixed and never echoes a
/// token, hash, key, signature or credential.
#[derive(Debug, Clone, PartialEq, Eq, thiserror::Error)]
pub enum EnrollError {
    #[error("the enrollment code is not recognized")]
    TokenInvalid,
    #[error("the enrollment code expired")]
    TokenExpired,
    #[error("the enrollment code was already used")]
    TokenUsed,
    #[error("the server is rate limiting enrollment attempts")]
    RateLimited,
    #[error("{0}")]
    InvalidRequest(String),
    #[error("the self-hosted server certificate is not trusted")]
    TlsUntrusted,
    #[error("the self-hosted server did not answer in time")]
    Timeout,
    #[error("the self-hosted server could not be reached")]
    ConnectFailed,
    #[error("the self-hosted server returned an unexpected identity")]
    ServerMismatch,
    #[error("the enrollment response was not valid")]
    InvalidBody,
    #[error("the self-hosted server does not use HTTPS but advertised a plaintext WebSocket")]
    InsecureDowngrade,
    #[error("the self-hosted server failed to complete enrollment")]
    ServerError,
}

/// Typed failures of the plain HTTP/TLS reachability probe.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum ProbeError {
    #[error("the self-hosted server certificate is not trusted")]
    TlsUntrusted,
    #[error("the self-hosted server did not answer in time")]
    Timeout,
    #[error("the self-hosted server could not be reached")]
    ConnectFailed,
    #[error("the client TLS configuration is invalid")]
    TlsConfiguration,
}

/// Typed failures of the WebSocket handshake self-check.
#[derive(Debug, Clone, Copy, PartialEq, Eq, thiserror::Error)]
pub enum WsProbeError {
    #[error("the advertised WebSocket address is invalid")]
    InvalidUrl,
    #[error("the self-hosted server certificate is not trusted")]
    TlsUntrusted,
    #[error("the TLS handshake failed")]
    TlsFailed,
    #[error("the relay did not answer in time")]
    Timeout,
    #[error("the relay could not be reached")]
    ConnectFailed,
    #[error("the relay rejected the Host credential")]
    CredentialRejected,
    #[error("the relay answered HTTP but did not complete the WebSocket handshake")]
    UpgradeFailed,
}

/// Detect whether a reqwest failure is a certificate rejection.
///
/// reqwest only exposes the outermost transport error, so the source chain is
/// walked for the rustls decision. Anything that is not specifically an invalid
/// certificate stays a generic connection failure instead of being mislabelled.
fn certificate_rejected(error: &reqwest::Error) -> bool {
    let mut source = std::error::Error::source(error);
    while let Some(cause) = source {
        if let Some(tls) = cause.downcast_ref::<rustls::Error>() {
            return matches!(tls, rustls::Error::InvalidCertificate(_));
        }
        source = cause.source();
    }
    false
}

fn probe_failure(error: reqwest::Error) -> ProbeError {
    if error.is_timeout() {
        ProbeError::Timeout
    } else if certificate_rejected(&error) {
        ProbeError::TlsUntrusted
    } else {
        ProbeError::ConnectFailed
    }
}

fn enroll_failure(error: reqwest::Error) -> EnrollError {
    match probe_failure(error) {
        ProbeError::Timeout => EnrollError::Timeout,
        ProbeError::TlsUntrusted => EnrollError::TlsUntrusted,
        ProbeError::ConnectFailed | ProbeError::TlsConfiguration => EnrollError::ConnectFailed,
    }
}

/// A CA-aware client for one Standalone Access origin.
///
/// The same client is used for the reachability probe, the enrollment
/// submission and (through its CA bundle) the WebSocket self-check, so a
/// self-signed deployment is trusted everywhere or nowhere.
pub struct StandaloneClient {
    base_url: String,
    http: reqwest::Client,
    ca_pem: Option<Vec<u8>>,
    request_timeout: Duration,
    probe_timeout: Duration,
}

impl StandaloneClient {
    /// Build a client for a validated absolute Access origin.
    pub fn new(
        access_origin: impl Into<String>,
        ca_pem: Option<Vec<u8>>,
    ) -> Result<Self, ProbeError> {
        let base_url = access_origin.into().trim_end_matches('/').to_string();
        let tls = super::ws::hybrid_tls(
            super::ws::roots_with_custom_ca(ca_pem.as_deref()),
            Vec::new(),
        );
        let http = reqwest::Client::builder()
            .use_preconfigured_tls(tls)
            .build()
            .map_err(|_| ProbeError::TlsConfiguration)?;
        Ok(Self {
            base_url,
            http,
            ca_pem,
            request_timeout: ENROLL_TIMEOUT,
            probe_timeout: PROBE_TIMEOUT,
        })
    }

    pub fn access_origin(&self) -> &str {
        &self.base_url
    }

    /// The deployment CA bundle this client trusts, if any.
    pub fn ca_pem(&self) -> Option<&[u8]> {
        self.ca_pem.as_deref()
    }

    #[cfg(test)]
    fn with_timeouts(mut self, request: Duration, probe: Duration) -> Self {
        self.request_timeout = request;
        self.probe_timeout = probe;
        self
    }

    /// Step one: prove the absolute URL is reachable and its TLS certificate is
    /// trusted. Any HTTP answer proves reachability; the status is returned so
    /// the caller can describe the answer without treating an unhealthy server
    /// as an unreachable one.
    pub async fn probe(&self) -> Result<u16, ProbeError> {
        let response = self
            .http
            .get(format!("{}{PROBE_PATH}", self.base_url))
            .timeout(self.probe_timeout)
            .send()
            .await
            .map_err(probe_failure)?;
        Ok(response.status().as_u16())
    }

    /// Step two: redeem the enrollment token with the signed proof of possession.
    pub async fn enroll(
        &self,
        request: &StandaloneEnrollRequest,
        identity: &HostIdentity,
    ) -> Result<StandaloneEnrollOutcome, EnrollError> {
        let hybrid_public_key = STANDARD.encode(identity.public_key());
        let fingerprint = identity.fingerprint();
        let signed_at_unix_ms = crate::util::now_unix_ms();
        let transcript = enroll_transcript(
            &self.base_url,
            &request.host_id,
            &fingerprint,
            &hybrid_public_key,
            signed_at_unix_ms,
        );
        let signature = identity.dual_signature(transcript.as_bytes());
        let body = serde_json::json!({
            "token": request.token,
            "hostId": request.host_id,
            "displayName": request.display_name,
            "osFamily": request.os_family,
            "hybridPublicKey": hybrid_public_key,
            "fingerprint": fingerprint,
            "signedAtUnixMs": signed_at_unix_ms,
            "signature": STANDARD.encode(signature.as_bytes()),
        });
        let response = self
            .http
            .post(format!("{}{ENROLL_PATH}", self.base_url))
            .header("content-type", "application/json")
            .header("accept", "application/json")
            .timeout(self.request_timeout)
            .json(&body)
            .send()
            .await
            .map_err(enroll_failure)?;
        let status = response.status();
        let bytes = response
            .bytes()
            .await
            .map_err(|_| EnrollError::InvalidBody)?;
        if bytes.len() > MAX_ENROLL_BODY {
            return Err(EnrollError::InvalidBody);
        }
        if !status.is_success() {
            return Err(rejected(status.as_u16(), &bytes));
        }
        let parsed: EnrollResponseBody =
            serde_json::from_slice(&bytes).map_err(|_| EnrollError::InvalidBody)?;
        parsed.into_outcome(self, request)
    }
}

/// Map one rejected enrollment response to the documented failure.
fn rejected(status: u16, body: &[u8]) -> EnrollError {
    #[derive(Deserialize)]
    struct ErrorBody {
        error: Option<String>,
        message: Option<String>,
    }
    let parsed: Option<ErrorBody> = serde_json::from_slice(body).ok();
    let code = parsed
        .as_ref()
        .and_then(|body| body.error.as_deref())
        .unwrap_or_default();
    match (status, code) {
        (401, _) | (_, "token_invalid") => EnrollError::TokenInvalid,
        (410, _) | (_, "token_expired") => EnrollError::TokenExpired,
        (409, _) | (_, "token_used") => EnrollError::TokenUsed,
        (429, _) | (_, "rate_limited") => EnrollError::RateLimited,
        (400, _) | (_, "invalid_request") => EnrollError::InvalidRequest(
            parsed
                .and_then(|body| body.message)
                .filter(|message| !message.trim().is_empty())
                .unwrap_or_else(|| "the server rejected the enrollment request".to_string()),
        ),
        _ => EnrollError::ServerError,
    }
}

#[derive(Deserialize)]
struct EnrollResponseBody {
    #[serde(rename = "hostId")]
    host_id: String,
    #[serde(rename = "accessOrigin")]
    access_origin: String,
    #[serde(rename = "wsUrl")]
    ws_url: String,
    #[serde(rename = "authorityId")]
    authority_id: String,
    #[serde(rename = "relayCredential")]
    relay_credential: String,
}

impl EnrollResponseBody {
    /// Validate the response against the request before the Hub persists
    /// anything.
    ///
    /// The endpoint echoes the Host id and origin it registered; a mismatch
    /// means the code was redeemed against a different deployment than the one
    /// the operator named. The authority id is derived from the origin by Access
    /// and is re-derived here so a proxy that rewrites the response cannot bind
    /// the Hub to an address it never authenticated. A plaintext WebSocket for a
    /// secure origin is refused instead of silently downgrading the credential.
    fn into_outcome(
        self,
        client: &StandaloneClient,
        request: &StandaloneEnrollRequest,
    ) -> Result<StandaloneEnrollOutcome, EnrollError> {
        if self.host_id != request.host_id {
            return Err(EnrollError::ServerMismatch);
        }
        if self.access_origin.trim_end_matches('/') != client.base_url {
            return Err(EnrollError::ServerMismatch);
        }
        if !crate::authority::standalone_authority_matches(&self.access_origin, &self.authority_id)
        {
            return Err(EnrollError::ServerMismatch);
        }
        let ws = whalerein_endpoint::parse_websocket_url_with_policy(
            &self.ws_url,
            whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
        )
        .map_err(|_| EnrollError::InvalidBody)?;
        if self.access_origin.starts_with("https://") && ws.scheme() == "ws" {
            return Err(EnrollError::InsecureDowngrade);
        }
        if URL_SAFE_NO_PAD
            .decode(self.relay_credential.as_bytes())
            .map(|bytes| bytes.len())
            != Ok(RELAY_CREDENTIAL_BYTES)
        {
            return Err(EnrollError::InvalidBody);
        }
        Ok(StandaloneEnrollOutcome {
            host_id: self.host_id,
            access_origin: self.access_origin,
            ws_url: self.ws_url,
            authority_id: self.authority_id,
            relay_credential: self.relay_credential,
        })
    }
}

/// Step three: perform the real Host WebSocket handshake against the advertised
/// relay with the freshly issued Host credential.
///
/// The handshake is the diagnostic: Access answers `401` when the whitelist
/// rejects the credential and a reverse proxy that does not forward `Upgrade`
/// answers plain HTTP, so both failures stay distinguishable from a TLS or
/// connection failure. The socket is closed immediately after the `101`; the
/// long-lived connection is owned by the relay transport.
pub async fn probe_websocket(
    ws_url: &str,
    host_id: &str,
    relay_credential: &str,
    ca_pem: Option<Vec<u8>>,
) -> Result<(), WsProbeError> {
    use tokio_tungstenite::tungstenite::client::IntoClientRequest as _;
    use tokio_tungstenite::tungstenite::http::HeaderValue;
    use tokio_tungstenite::Connector;

    let parsed = whalerein_endpoint::parse_websocket_url_with_policy(
        ws_url,
        whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
    )
    .map_err(|_| WsProbeError::InvalidUrl)?;
    let secure = parsed.scheme() == "wss";
    let mut request = parsed
        .as_str()
        .into_client_request()
        .map_err(|_| WsProbeError::InvalidUrl)?;
    let authorization = HeaderValue::from_str(&format!("Bearer host:{host_id}:{relay_credential}"))
        .map_err(|_| WsProbeError::InvalidUrl)?;
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::AUTHORIZATION,
        authorization,
    );
    request.headers_mut().insert(
        tokio_tungstenite::tungstenite::http::header::SEC_WEBSOCKET_PROTOCOL,
        HeaderValue::from_static(super::ws::SUBPROTOCOL),
    );
    let connector = if secure {
        Connector::Rustls(super::ws::tls_client_config(
            ca_pem.as_deref(),
            vec![b"http/1.1".to_vec()],
        ))
    } else {
        Connector::Plain
    };
    let attempt = tokio::time::timeout(
        WS_PROBE_TIMEOUT,
        tokio_tungstenite::connect_async_tls_with_config(request, None, false, Some(connector)),
    )
    .await;
    match attempt {
        Err(_) => Err(WsProbeError::Timeout),
        Ok(Err(error)) => Err(ws_failure(error)),
        Ok(Ok((mut socket, _response))) => {
            let _ = socket.close(None).await;
            Ok(())
        }
    }
}

fn ws_failure(error: tokio_tungstenite::tungstenite::Error) -> WsProbeError {
    use tokio_tungstenite::tungstenite::error::{Error, TlsError};
    match error {
        Error::Http(response) => match response.status().as_u16() {
            401 | 403 => WsProbeError::CredentialRejected,
            _ => WsProbeError::UpgradeFailed,
        },
        Error::Tls(TlsError::Rustls(error)) => match *error {
            rustls::Error::InvalidCertificate(_) => WsProbeError::TlsUntrusted,
            _ => WsProbeError::TlsFailed,
        },
        Error::Tls(_) => WsProbeError::TlsFailed,
        Error::Io(_) => WsProbeError::ConnectFailed,
        _ => WsProbeError::UpgradeFailed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use tokio::io::{AsyncReadExt, AsyncWriteExt};
    use tokio::net::TcpListener;

    #[test]
    fn transcript_matches_the_pinned_access_bytes() {
        assert_eq!(
            enroll_transcript(
                "https://access.example.test",
                "host-1",
                "fingerprint",
                "public-key",
                1_766_450_000_000
            ),
            "whalerein/v1/standalone-host-enroll-v1\n|https://access.example.test\n|host-1\n|fingerprint\n|public-key\n|1766450000000"
        );
    }

    #[test]
    fn request_and_outcome_debug_never_reveal_secrets() {
        let request = StandaloneEnrollRequest {
            token: "secret-enrollment-token".to_string(),
            host_id: "host-1".to_string(),
            display_name: "Studio".to_string(),
            os_family: "macos".to_string(),
        };
        let rendered = format!("{request:?}");
        assert!(!rendered.contains("secret-enrollment-token"));
        assert!(rendered.contains("host-1"));

        let outcome = StandaloneEnrollOutcome {
            host_id: "host-1".to_string(),
            access_origin: "https://access.example.test".to_string(),
            ws_url: "wss://access.example.test/v1/ws".to_string(),
            authority_id: "authority".to_string(),
            relay_credential: "secret-relay-credential".to_string(),
        };
        let rendered = format!("{outcome:?}");
        assert!(!rendered.contains("secret-relay-credential"));
    }

    #[test]
    fn failure_copy_never_echoes_a_credential() {
        for error in [
            EnrollError::TokenInvalid,
            EnrollError::TokenExpired,
            EnrollError::TokenUsed,
            EnrollError::RateLimited,
            EnrollError::TlsUntrusted,
            EnrollError::Timeout,
            EnrollError::ConnectFailed,
            EnrollError::ServerMismatch,
            EnrollError::InvalidBody,
            EnrollError::InsecureDowngrade,
            EnrollError::ServerError,
        ] {
            let text = error.to_string();
            assert!(!text.contains("secret"), "{text}");
        }
    }

    /// Bind a loopback listener and return its origin, so a test can put the
    /// exact origin it dials into the response body that Access echoes back.
    async fn listener_origin() -> (TcpListener, String) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let origin = format!("http://{}", listener.local_addr().unwrap());
        (listener, origin)
    }

    /// Answer the next request on `listener` with a fixed status and body.
    fn serve_on(
        listener: TcpListener,
        status: u16,
        body: String,
        content_type: &'static str,
    ) -> tokio::task::JoinHandle<String> {
        tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = vec![0u8; 64 * 1024];
            let mut read = 0;
            loop {
                let count = stream.read(&mut buffer[read..]).await.unwrap();
                read += count;
                let text = String::from_utf8_lossy(&buffer[..read]).to_string();
                if let Some(header_end) = text.find("\r\n\r\n") {
                    let length = text[..header_end]
                        .lines()
                        .find_map(|line| {
                            line.to_ascii_lowercase()
                                .strip_prefix("content-length:")
                                .and_then(|value| value.trim().parse::<usize>().ok())
                        })
                        .unwrap_or(0);
                    if read >= header_end + 4 + length {
                        break;
                    }
                }
            }
            let request = String::from_utf8_lossy(&buffer[..read]).to_string();
            let response = format!(
                "HTTP/1.1 {status} X\r\ncontent-type: {content_type}\r\ncontent-length: {}\r\nconnection: close\r\n\r\n{body}",
                body.len()
            );
            stream.write_all(response.as_bytes()).await.unwrap();
            let _ = stream.shutdown().await;
            request
        })
    }

    /// Accept connections without ever answering, so the caller times out.
    async fn serve_hanging() -> (String, tokio::task::JoinHandle<()>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            while let Ok((mut stream, _)) = listener.accept().await {
                tokio::spawn(async move {
                    let mut buffer = [0u8; 8192];
                    let _ = stream.read(&mut buffer).await;
                    tokio::time::sleep(Duration::from_secs(30)).await;
                });
            }
        });
        (format!("http://{address}"), handle)
    }

    fn enrollment_body(
        host_id: &str,
        access_origin: &str,
        ws_url: &str,
        relay_credential: &str,
    ) -> String {
        let authority = crate::authority::standalone_authority_id(access_origin);
        enrollment_body_with_authority(host_id, access_origin, ws_url, relay_credential, &authority)
    }

    fn enrollment_body_with_authority(
        host_id: &str,
        access_origin: &str,
        ws_url: &str,
        relay_credential: &str,
        authority: &str,
    ) -> String {
        format!(
            r#"{{"hostId":"{host_id}","accessOrigin":"{access_origin}","wsUrl":"{ws_url}","authorityId":"{authority}","relayCredential":"{relay_credential}"}}"#
        )
    }

    fn request() -> StandaloneEnrollRequest {
        StandaloneEnrollRequest {
            token: URL_SAFE_NO_PAD.encode([7u8; 32]),
            host_id: "host-1".to_string(),
            display_name: "Studio".to_string(),
            os_family: "macos".to_string(),
        }
    }

    fn credential() -> String {
        URL_SAFE_NO_PAD.encode([9u8; 32])
    }

    #[tokio::test]
    async fn probe_reports_reachability_and_the_http_answer() {
        let (listener, url) = listener_origin().await;
        let captured = serve_on(listener, 200, "ok".to_string(), "text/plain");
        let status = StandaloneClient::new(url, None)
            .unwrap()
            .probe()
            .await
            .unwrap();
        assert_eq!(status, 200);
        assert!(captured.await.unwrap().starts_with("GET /healthz"));

        // A reachable but unhealthy server is still reachable: step one is the
        // transport check, not a readiness check.
        let (listener, url) = listener_origin().await;
        let captured = serve_on(listener, 503, "{}".to_string(), "application/json");
        assert_eq!(
            StandaloneClient::new(url, None)
                .unwrap()
                .probe()
                .await
                .unwrap(),
            503
        );
        let _ = captured.await;
    }

    #[tokio::test]
    async fn probe_times_out_and_reports_an_unreachable_server() {
        let (url, hanging) = serve_hanging().await;
        let client = StandaloneClient::new(url, None)
            .unwrap()
            .with_timeouts(Duration::from_millis(50), Duration::from_millis(50));
        assert_eq!(client.probe().await, Err(ProbeError::Timeout));
        hanging.abort();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        assert_eq!(
            StandaloneClient::new(format!("http://{address}"), None)
                .unwrap()
                .probe()
                .await,
            Err(ProbeError::ConnectFailed)
        );
    }

    #[tokio::test]
    async fn enrollment_signs_the_pinned_transcript_and_returns_the_relay_credential() {
        let (listener, origin) = listener_origin().await;
        let body = enrollment_body("host-1", &origin, "ws://127.0.0.1:1/v1/ws", &credential());
        let captured = serve_on(listener, 200, body, "application/json");
        let identity = HostIdentity::generate();
        let outcome = StandaloneClient::new(origin.clone(), None)
            .unwrap()
            .enroll(&request(), &identity)
            .await
            .unwrap();
        assert_eq!(outcome.host_id, "host-1");
        assert_eq!(outcome.access_origin, origin);
        assert_eq!(outcome.ws_url, "ws://127.0.0.1:1/v1/ws");
        assert_eq!(outcome.relay_credential, credential());
        assert!(!format!("{outcome:?}").contains(&credential()));

        let captured = captured.await.unwrap();
        assert!(captured.starts_with("POST /v1/standalone/hosts/enroll"));
        let json_start = captured.find("\r\n\r\n").unwrap() + 4;
        let value: serde_json::Value = serde_json::from_str(&captured[json_start..]).unwrap();
        let signed_at = value["signedAtUnixMs"].as_i64().unwrap();
        assert_eq!(value["hostId"], "host-1");
        assert_eq!(value["displayName"], "Studio");
        assert_eq!(value["osFamily"], "macos");
        assert_eq!(value["fingerprint"], identity.fingerprint());
        let public_key = value["hybridPublicKey"].as_str().unwrap();
        assert_eq!(
            STANDARD.decode(public_key).unwrap(),
            identity.public_key().to_vec()
        );
        let transcript = enroll_transcript(
            &origin,
            "host-1",
            &identity.fingerprint(),
            public_key,
            signed_at,
        );
        let signature = STANDARD
            .decode(value["signature"].as_str().unwrap())
            .unwrap();
        let public =
            whalerein_crypto::HybridPublicKey::try_from(identity.public_key().as_slice()).unwrap();
        public
            .verify(
                transcript.as_bytes(),
                &whalerein_crypto::HybridSignature::try_from(signature.as_slice()).unwrap(),
            )
            .unwrap();
    }

    #[tokio::test]
    async fn enrollment_maps_every_documented_rejection() {
        for (status, body, expected) in [
            (
                401,
                r#"{"error":"token_invalid"}"#,
                EnrollError::TokenInvalid,
            ),
            (
                410,
                r#"{"error":"token_expired"}"#,
                EnrollError::TokenExpired,
            ),
            (409, r#"{"error":"token_used"}"#, EnrollError::TokenUsed),
            (429, r#"{"error":"rate_limited"}"#, EnrollError::RateLimited),
            (
                400,
                r#"{"error":"invalid_request","message":"hostId is not a routable host id"}"#,
                EnrollError::InvalidRequest("hostId is not a routable host id".to_string()),
            ),
            (
                400,
                r#"{"error":"invalid_request"}"#,
                EnrollError::InvalidRequest(
                    "the server rejected the enrollment request".to_string(),
                ),
            ),
            (500, r#"{"error":"internal"}"#, EnrollError::ServerError),
        ] {
            let (listener, url) = listener_origin().await;
            let captured = serve_on(listener, status, body.to_string(), "application/json");
            let client = StandaloneClient::new(url, None).unwrap();
            assert_eq!(
                client.enroll(&request(), &HostIdentity::generate()).await,
                Err(expected),
                "status {status}"
            );
            let _ = captured.await;
        }
    }

    /// Build one response body for the direct validator test.
    fn body_with(
        host_id: &str,
        access_origin: &str,
        ws_url: &str,
        relay_credential: &str,
        authority: &str,
    ) -> EnrollResponseBody {
        EnrollResponseBody {
            host_id: host_id.to_string(),
            access_origin: access_origin.to_string(),
            ws_url: ws_url.to_string(),
            authority_id: authority.to_string(),
            relay_credential: relay_credential.to_string(),
        }
    }

    #[test]
    fn enrollment_validates_the_response_identity_and_shape() {
        let client = StandaloneClient::new("https://access.example.test", None).unwrap();
        let request = request();
        let authority = crate::authority::standalone_authority_id("https://access.example.test");
        let valid = || {
            body_with(
                "host-1",
                "https://access.example.test",
                "wss://access.example.test/v1/ws",
                &credential(),
                &authority,
            )
        };
        assert!(valid().into_outcome(&client, &request).is_ok());

        let cases = [
            (
                body_with(
                    "other-host",
                    "https://access.example.test",
                    "wss://access.example.test/v1/ws",
                    &credential(),
                    &authority,
                ),
                EnrollError::ServerMismatch,
            ),
            (
                body_with(
                    "host-1",
                    "https://other.example.test",
                    "wss://other.example.test/v1/ws",
                    &credential(),
                    &crate::authority::standalone_authority_id("https://other.example.test"),
                ),
                EnrollError::ServerMismatch,
            ),
            (
                body_with(
                    "host-1",
                    "https://access.example.test",
                    "wss://access.example.test/v1/ws",
                    &credential(),
                    "0000000000000000000000000000000000000000000000000000000000000000",
                ),
                EnrollError::ServerMismatch,
            ),
            (
                body_with(
                    "host-1",
                    "https://access.example.test",
                    "ws://access.example.test/v1/ws",
                    &credential(),
                    &authority,
                ),
                EnrollError::InsecureDowngrade,
            ),
            (
                body_with(
                    "host-1",
                    "https://access.example.test",
                    "not-a-websocket-url",
                    &credential(),
                    &authority,
                ),
                EnrollError::InvalidBody,
            ),
            (
                body_with(
                    "host-1",
                    "https://access.example.test",
                    "wss://access.example.test/v1/ws",
                    "too-short",
                    &authority,
                ),
                EnrollError::InvalidBody,
            ),
        ];
        for (body, expected) in cases {
            assert_eq!(body.into_outcome(&client, &request), Err(expected));
        }
    }

    #[tokio::test]
    async fn enrollment_rejects_a_malformed_success_body() {
        let (listener, url) = listener_origin().await;
        let captured = serve_on(
            listener,
            200,
            r#"{"hostId":"#.to_string(),
            "application/json",
        );
        let client = StandaloneClient::new(url, None).unwrap();
        assert_eq!(
            client.enroll(&request(), &HostIdentity::generate()).await,
            Err(EnrollError::InvalidBody)
        );
        let _ = captured.await;
    }

    #[tokio::test]
    async fn enrollment_against_an_unreachable_server_is_a_connect_failure() {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        drop(listener);
        let client = StandaloneClient::new(format!("http://{address}"), None).unwrap();
        assert_eq!(
            client.enroll(&request(), &HostIdentity::generate()).await,
            Err(EnrollError::ConnectFailed)
        );
    }

    /// A minimal RFC 6455 server that captures the upgrade request and answers
    /// the handshake. It never reads frames, because the probe closes at once.
    #[allow(clippy::result_large_err)]
    async fn serve_websocket() -> (u16, tokio::task::JoinHandle<String>) {
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let address = listener.local_addr().unwrap();
        let handle = tokio::spawn(async move {
            let (stream, _) = listener.accept().await.unwrap();
            let captured = std::sync::Arc::new(std::sync::Mutex::new(String::new()));
            let recorded = std::sync::Arc::clone(&captured);
            let mut socket = tokio_tungstenite::accept_hdr_async(
                stream,
                move |request: &tokio_tungstenite::tungstenite::handshake::server::Request,
                      mut response: tokio_tungstenite::tungstenite::handshake::server::Response| {
                    *recorded.lock().unwrap() = request
                        .headers()
                        .get("authorization")
                        .and_then(|value| value.to_str().ok())
                        .unwrap_or_default()
                        .to_string();
                    response.headers_mut().insert(
                        "sec-websocket-protocol",
                        tokio_tungstenite::tungstenite::http::HeaderValue::from_static(
                            super::super::ws::SUBPROTOCOL,
                        ),
                    );
                    Ok(response)
                },
            )
            .await
            .unwrap();
            let _ = socket.close(None).await;
            let captured = captured.lock().unwrap().clone();
            captured
        });
        (address.port(), handle)
    }

    #[tokio::test]
    async fn websocket_probe_performs_the_real_handshake_with_the_host_bearer() {
        let (port, captured) = serve_websocket().await;
        let relay_credential = credential();
        probe_websocket(
            &format!("ws://127.0.0.1:{port}/v1/ws"),
            "host-1",
            &relay_credential,
            None,
        )
        .await
        .unwrap();
        assert_eq!(
            captured.await.unwrap(),
            format!("Bearer host:host-1:{relay_credential}")
        );
    }

    #[tokio::test]
    async fn websocket_probe_distinguishes_upgrade_and_connect_failures() {
        // A TCP peer that answers plain HTTP (no Upgrade) is a broken proxy.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer).await;
            let _ = stream
                .write_all(b"HTTP/1.1 200 OK\r\ncontent-length: 0\r\n\r\n")
                .await;
        });
        assert_eq!(
            probe_websocket(
                &format!("ws://127.0.0.1:{port}/v1/ws"),
                "host-1",
                &credential(),
                None,
            )
            .await,
            Err(WsProbeError::UpgradeFailed)
        );
        server.await.unwrap();

        // Access rejects an unknown or revoked Host credential at the handshake.
        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        let server = tokio::spawn(async move {
            let (mut stream, _) = listener.accept().await.unwrap();
            let mut buffer = [0u8; 8192];
            let _ = stream.read(&mut buffer).await;
            let _ = stream
                .write_all(b"HTTP/1.1 401 Unauthorized\r\ncontent-length: 0\r\n\r\n")
                .await;
        });
        assert_eq!(
            probe_websocket(
                &format!("ws://127.0.0.1:{port}/v1/ws"),
                "host-1",
                &credential(),
                None,
            )
            .await,
            Err(WsProbeError::CredentialRejected)
        );
        server.await.unwrap();

        let listener = TcpListener::bind("127.0.0.1:0").await.unwrap();
        let port = listener.local_addr().unwrap().port();
        drop(listener);
        assert_eq!(
            probe_websocket(
                &format!("ws://127.0.0.1:{port}/v1/ws"),
                "host-1",
                &credential(),
                None,
            )
            .await,
            Err(WsProbeError::ConnectFailed)
        );

        assert_eq!(
            probe_websocket("not a url", "host-1", &credential(), None).await,
            Err(WsProbeError::InvalidUrl)
        );
        // A scheme that cannot carry a Host credential never reaches the wire.
        assert_eq!(
            probe_websocket("https://access.example.test/v1/ws", "host-1", "x", None).await,
            Err(WsProbeError::InvalidUrl)
        );
    }
}
