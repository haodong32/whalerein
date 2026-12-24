//! HTTPS client for the WhaleRein Access HTTP surface.
//!
//! All bodies use the proto3 JSON encoding of `proto/v1`. The client never
//! exposes these DTOs outside Core.

use std::sync::Arc;
use std::time::Duration;

use base64::{engine::general_purpose::URL_SAFE_NO_PAD, Engine as _};
use reqwest::header::{ACCEPT, AUTHORIZATION, CONTENT_TYPE};
use reqwest::{Client, StatusCode};
use ring::signature::Ed25519KeyPair;
use serde::de::DeserializeOwned;
use url::Url;
use whalerein_proto::{
    ErrorCode, HostDirectory, HostInfo, HostList, HostRequest, PairingClaimRequest,
    PairingClaimResponse, RequestReceipt, RequestState,
};

use crate::access::transport::{TransportBudget, RELAY_EPOCH_V6};
use crate::api::{error_code_name, CoreError, CoreResult};
use crate::diagnostics::journal::{request_id_for_log, DiagnosticKind, Diagnostics};
use crate::util::now_unix_ms;

#[cfg(any(test, feature = "test-support"))]
use whalerein_proto::{OnlineStatus, RequestKind};

mod relay_objects;

pub use relay_objects::RelayObjectStreamError;
#[cfg(test)]
use relay_objects::{apply_signed_header, RELAY_OBJECT_PART_BYTES};

const SESSION_PROOF_PREFIX: &str = "whalerein/v1/session-proof";
/// Access caps one Host directory page at 500 entries and its offset at
/// 1,000,000 (`X-Whalerein-Hosts-Truncated` + `offset` contract). Keep the
/// page loop bounded so a misbehaving server cannot spin forever.
const HOST_LIST_MAX_OFFSET: usize = 1_000_000;
const HOST_LIST_MAX_PAGES: usize = HOST_LIST_MAX_OFFSET / 500 + 2;

/// The canonical session-proof text the Host verifies byte-for-byte.
///
/// This exact byte string is the contract shared with
/// `services/access/internal/external/host_clients.go` and the Host verifier.
/// The proof now travels inside the authenticated SIGMA-I message 3 instead of
/// an HTTPS POST, so this builder is the single source of truth for both the
/// signer in Core and the golden-vector tests.
pub(crate) fn session_proof_input(
    session_id: &str,
    host_id: &str,
    device_id: &str,
    channel_id: &str,
    transcript_hash: &[u8; 32],
    issued: i64,
    expires: i64,
) -> String {
    format!(
        "{}|{}|{}|{}|{}|{}|{}|{}",
        SESSION_PROOF_PREFIX,
        session_id,
        host_id,
        device_id,
        channel_id,
        URL_SAFE_NO_PAD.encode(transcript_hash),
        issued,
        expires
    )
}

/// The App-session material needed to sign one in-band `SessionProof`.
///
/// `proof_key` is the PKCS#8 document of the per-session Ed25519 key; it never
/// leaves the process and is wiped on drop.
pub(crate) struct SessionProofKey {
    pub session_id: String,
    pub proof_key: zeroize::Zeroizing<Vec<u8>>,
}

impl SessionProofKey {
    /// Ed25519 public key of this App-session proof key.
    ///
    /// The Cloud-signed `ScopedAuthority` binds the same immutable key. Core
    /// compares the two before staging an authority in message 1 or relaying a
    /// renewal: a changed key can never verify a Host-side proof, so it must
    /// fail closed locally instead of poisoning the channel/authority cache.
    pub(crate) fn public_key(&self) -> CoreResult<Vec<u8>> {
        let pair = Ed25519KeyPair::from_pkcs8(&self.proof_key)
            .map_err(|_| CoreError::AuthenticationRequired)?;
        Ok(ring::signature::KeyPair::public_key(&pair)
            .as_ref()
            .to_vec())
    }
}

/// Sign and encode the session proof bound to the pre-finish transcript hash.
///
/// The `SessionProof` is carried as `ChannelFinish.session_proof` in SIGMA-I
/// message 3. Binding it to `transcript_hash` (the `msg1 || msg2` hash) makes a
/// recorded message 3 unusable in another handshake.
pub(crate) fn signed_session_proof(
    key: &SessionProofKey,
    host_id: &str,
    device_id: &str,
    channel_id: &str,
    transcript_hash: &[u8; 32],
    issued_at_unix_ms: i64,
    expires_at_unix_ms: i64,
) -> CoreResult<whalerein_proto::SessionProof> {
    let pair = Ed25519KeyPair::from_pkcs8(&key.proof_key)
        .map_err(|_| CoreError::AuthenticationRequired)?;
    let input = session_proof_input(
        &key.session_id,
        host_id,
        device_id,
        channel_id,
        transcript_hash,
        issued_at_unix_ms,
        expires_at_unix_ms,
    );
    let signature = pair.sign(input.as_bytes());
    Ok(whalerein_proto::SessionProof {
        session_id: key.session_id.clone(),
        host_id: host_id.to_owned(),
        device_id: device_id.to_owned(),
        channel_id: channel_id.to_owned(),
        transcript_hash: transcript_hash.to_vec(),
        issued_at_unix_ms,
        expires_at_unix_ms,
        signature: signature.as_ref().to_vec(),
    })
}

pub const TRACE_HEADER: &str = "x-whalerein-trace-id";
/// Every raw relay-directory request carries the coordinated relay epoch.
pub const RELAY_EPOCH_HEADER: &str = "WhaleRein-Relay-Epoch";
pub const DEFAULT_TIMEOUT: Duration = Duration::from_secs(15);
#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
pub const DEFAULT_POLL_INTERVAL: Duration = Duration::from_millis(100);
/// Time held back from an authorized wait for exactly one final authoritative
/// `GET /v1/requests/{id}`. It is spent only when the wait would otherwise end
/// without a proven outcome.
pub const FINAL_LOOKUP_RESERVE: Duration = Duration::from_secs(2);
pub const DEFAULT_REQUEST_TIMEOUT: Duration = Duration::from_secs(30);

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum AccessErrorKind {
    /// Connection setup failed before an HTTP request could be sent.
    NotSent,
    Transport,
    Http,
    Protocol,
    Timeout,
    /// A bounded wait for an RPC reply, queue slot or socket write elapsed.
    /// The transport is still usable, so callers may retry within the command
    /// budget; a genuine protocol/terminal timeout keeps `Timeout`.
    WaitTimeout,
    /// The TLS handshake was refused because the peer certificate is not
    /// trusted. Kept distinct from `NotSent`/`Transport` so a self-hosted
    /// deployment can offer the CA import path instead of a generic outage.
    TlsUntrusted,
    /// The operating system denied the connection to a local-network peer (the
    /// iOS/Android local-network permission) or reported the network
    /// unreachable before any HTTP exchange.
    NetworkDenied,
}

/// Stable authority reason for a workspace whose traffic quota is used up.
/// It is the one documented non-credential terminal reason.
pub const QUOTA_EXHAUSTED_REASON: &str = "quota_exhausted";

/// The closed set of `ErrorResponse.reason` values that prove authority ended
/// for a long-lived observation. Every other documented reason is a
/// request-scoped relay/object outcome and must keep its numeric `ErrorCode`.
pub(crate) const TERMINAL_AUTHORITY_REASONS: [&str; 5] = [
    "session_revoked",
    "grant_revoked",
    "host_removed",
    "host_disabled",
    "authority_unavailable",
];

#[derive(Debug, Clone)]
pub struct AccessError {
    pub kind: AccessErrorKind,
    pub status: Option<u16>,
    /// Stable ErrorResponse code when Access returned one.
    pub code: Option<ErrorCode>,
    /// Sanitized message. Never contains request bodies.
    pub message: String,
    /// Stable authority reason from Access. A non-empty reason is terminal for
    /// a long-lived observation; an empty reason keeps the ErrorCode behavior.
    pub reason: String,
    /// Meter named by a `quota_exhausted` refusal (`relay` or `object`).
    pub meter: Option<String>,
    /// Absolute RFC 3339 reset instant named by a `quota_exhausted` refusal.
    /// The raw value is preserved even when it cannot be parsed, so a caller
    /// can still report the quota state instead of retrying.
    pub reset_at: Option<String>,
    /// Server hint in milliseconds from a WebSocket `quota_exhausted` status
    /// (`WsFrame.retry_after_ms`). `None` when Access did not supply one.
    pub retry_after_ms: Option<u32>,
}

impl AccessError {
    pub fn transport(message: impl Into<String>) -> Self {
        Self {
            kind: AccessErrorKind::Transport,
            status: None,
            code: None,
            message: message.into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    fn not_sent() -> Self {
        Self {
            kind: AccessErrorKind::NotSent,
            status: None,
            code: None,
            message: "Access connection failed".into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    pub(crate) fn definitely_not_sent(&self) -> bool {
        self.kind == AccessErrorKind::NotSent
    }

    pub fn protocol(message: impl Into<String>) -> Self {
        Self {
            kind: AccessErrorKind::Protocol,
            status: None,
            code: None,
            message: message.into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    /// A retryable wait timeout: the reply, queue slot or socket write did not
    /// complete in time, but nothing proves the operation was rejected.
    pub fn wait_timeout(message: impl Into<String>) -> Self {
        Self {
            kind: AccessErrorKind::WaitTimeout,
            status: None,
            code: None,
            message: message.into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    pub fn timeout() -> Self {
        Self {
            kind: AccessErrorKind::Timeout,
            status: None,
            code: None,
            message: "request timed out".into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    /// A TLS handshake refusal caused by an untrusted peer certificate.
    pub fn tls_untrusted() -> Self {
        Self {
            kind: AccessErrorKind::TlsUntrusted,
            status: None,
            code: None,
            message: "the TLS certificate presented by Access is not trusted".into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    /// A local-network connection the platform denied or could not route.
    pub fn network_denied() -> Self {
        Self {
            kind: AccessErrorKind::NetworkDenied,
            status: None,
            code: None,
            message: "the local network denied the Access connection".into(),
            reason: String::new(),
            meter: None,
            reset_at: None,
            retry_after_ms: None,
        }
    }

    pub fn is_retryable_transport(&self) -> bool {
        matches!(
            self.kind,
            AccessErrorKind::Transport | AccessErrorKind::NotSent | AccessErrorKind::WaitTimeout
        ) && self.status.is_none()
    }

    /// Whether Access reported a workspace traffic-quota block. This is a
    /// cost-control state, not a credential or authorization rejection.
    pub fn quota_exhausted(&self) -> bool {
        self.reason == QUOTA_EXHAUSTED_REASON
    }

    /// Reason that must close a long-lived observation because authority
    /// ended. Object-transport reasons are scoped to one request and keep the
    /// numeric error code instead of masquerading as an authorization end.
    /// `quota_exhausted` is excluded because it keeps the pairing and resumes
    /// at its reset time instead of ending authority.
    pub(crate) fn terminal_authority_reason(&self) -> Option<&str> {
        TERMINAL_AUTHORITY_REASONS
            .contains(&self.reason.as_str())
            .then_some(self.reason.as_str())
    }
}

impl std::fmt::Display for AccessError {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        write!(f, "{}", self.message)
    }
}

impl std::error::Error for AccessError {}

/// Whether an error chain carries a TLS certificate rejection.
///
/// `reqwest` and `tokio-tungstenite` both wrap the rustls failure several
/// layers deep and expose only a generic connect error at the surface, so the
/// source chain is inspected instead of matching one concrete wrapper type.
/// Only an explicit rustls certificate error (or an unambiguous certificate
/// message) counts; a plain TCP refusal stays an ordinary transport failure.
pub(crate) fn is_certificate_rejection(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(rustls_error) = source.downcast_ref::<rustls::Error>() {
            if matches!(
                rustls_error,
                rustls::Error::InvalidCertificate(_) | rustls::Error::NoCertificatesPresented
            ) {
                return true;
            }
        }
        let message = source.to_string().to_ascii_lowercase();
        if message.contains("certificate")
            && (message.contains("invalid")
                || message.contains("unknown")
                || message.contains("not trusted")
                || message.contains("untrusted")
                || message.contains("verify"))
        {
            return true;
        }
        current = source.source();
    }
    false
}

/// Whether an error chain shows the platform denied or could not route a
/// local-network connection.
///
/// Mobile local-network privacy denials surface as `EPERM`/`EACCES` or as
/// `ENETUNREACH`/`EHOSTUNREACH` depending on the platform, so both the typed
/// `io::ErrorKind` and the documented message spellings are accepted.
pub(crate) fn is_network_denial(error: &(dyn std::error::Error + 'static)) -> bool {
    let mut current = Some(error);
    while let Some(source) = current {
        if let Some(io_error) = source.downcast_ref::<std::io::Error>() {
            if matches!(
                io_error.kind(),
                std::io::ErrorKind::PermissionDenied
                    | std::io::ErrorKind::NetworkUnreachable
                    | std::io::ErrorKind::HostUnreachable
            ) {
                return true;
            }
        }
        let message = source.to_string().to_ascii_lowercase();
        if message.contains("operation not permitted")
            || message.contains("network is unreachable")
            || message.contains("no route to host")
            || message.contains("local network")
        {
            return true;
        }
        current = source.source();
    }
    false
}

#[derive(serde::Deserialize)]
#[serde(rename_all = "lowercase")]
pub(crate) enum CloudPairingState {
    Pending,
    Ready,
    Terminal,
}

/// Host-owned display metadata a client may preview before pairing.
///
/// The values are advisory decoration only: they never authorize a pairing,
/// pin a key, decide the prompt or reach persisted configuration. Access has
/// already bounded them, and Core drops any field that is empty, oversized or
/// contains control characters instead of failing the whole preview.
#[derive(Debug, Clone, Default, PartialEq, Eq)]
pub struct HostDirectoryPreview {
    pub display_name: String,
    pub os_family: String,
}

impl HostDirectoryPreview {
    fn bounded(directory: HostDirectory) -> Self {
        Self {
            display_name: bounded_directory_field(
                &directory.display_name,
                MAX_DIRECTORY_DISPLAY_NAME_CHARS,
            ),
            os_family: bounded_directory_field(&directory.os_family, MAX_DIRECTORY_OS_FAMILY_CHARS),
        }
    }
}

const MAX_DIRECTORY_BODY_BYTES: usize = 16 * 1024;
const MAX_DIRECTORY_DISPLAY_NAME_CHARS: usize = 120;
const MAX_DIRECTORY_OS_FAMILY_CHARS: usize = 32;
const MAX_INVITATION_TOKEN_BYTES: usize = 8 * 1024;

/// Drop a field rather than fail the preview when Access sends something the
/// prompt cannot show safely. Trimming is not a truncation: an oversized value
/// is dropped exactly like an empty one.
fn bounded_directory_field(value: &str, max_chars: usize) -> String {
    let value = value.trim();
    if value.is_empty() || value.chars().count() > max_chars || value.chars().any(char::is_control)
    {
        String::new()
    } else {
        value.to_owned()
    }
}

#[derive(Clone)]
pub struct AccessClient {
    http: Client,
    provider_http: Client,
    base: Url,
    token: Option<String>,
    request_timeout: Duration,
    /// Bound for the advisory pre-pair directory read. The production value
    /// matches normal pairing calls; tests shorten it.
    directory_timeout: Duration,
    #[cfg(any(test, feature = "test-support"))]
    poll_interval: Duration,
    transport: TransportBudget,
    response_limit: usize,
    pub(crate) diagnostics: Arc<Diagnostics>,
    cloud_session: Option<(String, Arc<dyn crate::security::SecretStore>)>,
}

impl std::fmt::Debug for AccessClient {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("AccessClient")
            .field("base", &self.base.as_str())
            .field("authenticated", &self.token.is_some())
            .finish_non_exhaustive()
    }
}

impl AccessClient {
    #[cfg(test)]
    pub fn new(base: Url, token: Option<String>) -> Result<Self, AccessError> {
        Self::with_trust(base, token, None, None, Arc::default())
    }

    /// Open Access with both trust inputs: an explicit custom CA (which
    /// replaces everything) and the platform anchors an app supplies when the
    /// platform store cannot be enumerated by Rust.
    #[cfg(test)]
    pub fn with_trust(
        base: Url,
        token: Option<String>,
        ca_pem: Option<&[u8]>,
        platform_roots: Option<&[u8]>,
        diagnostics: Arc<Diagnostics>,
    ) -> Result<Self, AccessError> {
        // One trust decision for both transports: platform verification by
        // default, or exactly the supplied CA bundle.
        let tls = super::tls::client_config(ca_pem, platform_roots, &[])?;
        let provider_tls = super::tls::provider_client_config(ca_pem, platform_roots)?;
        let http = Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*tls).clone())
            .build()
            .map_err(|_| AccessError::transport("HTTP client initialization failed"))?;
        let provider_http = Client::builder()
            .timeout(DEFAULT_TIMEOUT)
            .user_agent(concat!("whalerein-core/", env!("CARGO_PKG_VERSION")))
            .use_preconfigured_tls((*provider_tls).clone())
            .build()
            .map_err(|_| AccessError::transport("provider HTTP client initialization failed"))?;
        Self::with_clients(base, token, http, provider_http, diagnostics)
    }

    /// Open Access reusing prebuilt HTTP clients so callers share TCP/TLS
    /// connection pools across requests.
    pub(crate) fn with_clients(
        base: Url,
        token: Option<String>,
        http: Client,
        provider_http: Client,
        diagnostics: Arc<Diagnostics>,
    ) -> Result<Self, AccessError> {
        if !matches!(base.scheme(), "https" | "http")
            || base.host_str().is_none()
            || !base.username().is_empty()
            || base.password().is_some()
            || base.fragment().is_some()
        {
            return Err(AccessError::protocol("invalid Access URL"));
        }
        let transport = TransportBudget::default();
        Ok(Self {
            http,
            provider_http,
            base,
            token,
            request_timeout: DEFAULT_REQUEST_TIMEOUT,
            directory_timeout: DEFAULT_TIMEOUT,
            #[cfg(any(test, feature = "test-support"))]
            poll_interval: DEFAULT_POLL_INTERVAL,
            transport,
            response_limit: https_body_limit(transport.envelope_bytes),
            diagnostics,
            cloud_session: None,
        })
    }

    pub fn trace_id(&self) -> &str {
        self.diagnostics.trace_id()
    }

    pub(crate) fn request_timeout(&self) -> Duration {
        self.request_timeout
    }

    pub(crate) fn with_transport_budget(mut self, transport: TransportBudget) -> Self {
        self.transport = transport;
        self.response_limit = https_body_limit(transport.envelope_bytes);
        self
    }

    pub(crate) fn transport_budget(&self) -> TransportBudget {
        self.transport
    }

    pub(crate) fn with_cloud_session(
        mut self,
        id: String,
        secrets: Arc<dyn crate::security::SecretStore>,
    ) -> Self {
        self.cloud_session = Some((id, secrets));
        self
    }

    pub(crate) fn cloud_session_id(&self) -> Option<&str> {
        self.cloud_session.as_ref().map(|(id, _)| id.as_str())
    }

    fn matching_cloud_region(
        &self,
        device_id: Option<&str>,
    ) -> crate::api::CoreResult<Option<crate::account::native::RegionalSession>> {
        let Some((id, secrets)) = &self.cloud_session else {
            return Ok(None);
        };
        let current =
            crate::account::native::AccountClient::local_regional_session(secrets, device_id)?;
        // The regional bearer is a short-lived permit that rotates on renewal,
        // so identity is the session, not the exact credential a client was
        // built with. A rebuilt client always presents the current permit.
        Ok(current.filter(|current| current.id == *id))
    }

    pub(crate) fn cloud_session_current(
        &self,
        device_id: Option<&str>,
    ) -> crate::api::CoreResult<Option<bool>> {
        self.cloud_session
            .as_ref()
            .map(|_| {
                self.matching_cloud_region(device_id)
                    .map(|matched| matched.is_some())
            })
            .transpose()
    }

    fn check_cloud_session(&self) -> Result<(), AccessError> {
        if self.cloud_session.is_none() {
            return Ok(());
        }
        let Ok(Some(current)) = self.matching_cloud_region(None) else {
            return Err(AccessError {
                kind: AccessErrorKind::Http,
                status: Some(401),
                code: None,
                message: "Cloud App session ended".into(),
                reason: "session_revoked".into(),
                meter: None,
                reset_at: None,
                retry_after_ms: None,
            });
        };
        // The transport was built for one exact Access origin, so it stays
        // valid only while this session still caches a permit for that origin.
        // Keying the cache by origin makes this an explicit lookup rather than
        // a remembered origin comparison.
        if current.permission_for(self.base.as_str()).is_none() {
            return Err(AccessError::transport("the active regional route changed"));
        }
        Ok(())
    }

    pub(crate) fn has_token(&self, token: &str) -> bool {
        self.token.as_deref() == Some(token)
    }

    pub fn base_url(&self) -> &Url {
        &self.base
    }

    /// Override polling behavior for isolated unit tests.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub fn set_poll_timing(&mut self, request_timeout: Duration, poll_interval: Duration) {
        self.request_timeout = request_timeout;
        self.poll_interval = poll_interval;
    }

    #[cfg(test)]
    pub(crate) fn set_directory_timeout(&mut self, timeout: Duration) {
        self.directory_timeout = timeout;
    }

    fn endpoint(&self, segments: &[&str]) -> Result<Url, AccessError> {
        let mut url = self.base.clone();
        {
            let mut path = url
                .path_segments_mut()
                .map_err(|_| AccessError::protocol("Access URL cannot have path segments"))?;
            path.pop_if_empty();
            for segment in segments {
                path.push(segment);
            }
        }
        Ok(url)
    }

    fn request(
        &self,
        method: reqwest::Method,
        url: Url,
        trace_id: Option<&str>,
    ) -> reqwest::RequestBuilder {
        self.request_with_auth(method, url, trace_id, true)
    }

    fn request_with_auth(
        &self,
        method: reqwest::Method,
        url: Url,
        trace_id: Option<&str>,
        authenticate: bool,
    ) -> reqwest::RequestBuilder {
        let mut builder = self
            .http
            .request(method, url)
            .header(ACCEPT, "application/json")
            .header(CONTENT_TYPE, "application/json");
        if authenticate {
            if let Some(token) = &self.token {
                builder = builder.header(AUTHORIZATION, format!("Bearer {token}"));
            }
        }
        builder = builder.header(TRACE_HEADER, trace_id.unwrap_or_else(|| self.trace_id()));
        builder
    }

    async fn send<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
    ) -> Result<T, AccessError> {
        self.send_observing(builder, true, |_| {}).await
    }

    async fn send_observing<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        log_exchange: bool,
        observe_headers: impl FnOnce(&reqwest::header::HeaderMap),
    ) -> Result<T, AccessError> {
        self.send_observing_limit(builder, log_exchange, observe_headers, self.response_limit)
            .await
    }

    async fn send_observing_limit<T: DeserializeOwned>(
        &self,
        builder: reqwest::RequestBuilder,
        log_exchange: bool,
        observe_headers: impl FnOnce(&reqwest::header::HeaderMap),
        limit: usize,
    ) -> Result<T, AccessError> {
        self.check_cloud_session()?;
        let started = std::time::Instant::now();
        let response = builder.send().await.map_err(|error| {
            let tls_untrusted = is_certificate_rejection(&error);
            let is_local_target = self
                .base
                .host_str()
                .is_some_and(whalerein_endpoint::is_local_network_host);
            let network_denied = !tls_untrusted && is_local_target && is_network_denial(&error);
            if log_exchange {
                let code = if tls_untrusted {
                    "tls_untrusted"
                } else if network_denied {
                    "local_network_denied"
                } else if error.is_timeout() {
                    "timeout"
                } else if error.is_connect() {
                    "connection_failed"
                } else {
                    "unavailable"
                };
                self.diagnostics
                    .record(DiagnosticKind::HttpTransportFailed {
                        code,
                        elapsed_ms: started.elapsed().as_millis() as u64,
                    });
            }
            if tls_untrusted {
                AccessError::tls_untrusted()
            } else if network_denied {
                AccessError::network_denied()
            } else if error.is_connect() || error.is_builder() {
                AccessError::not_sent()
            } else {
                AccessError::transport("Access request failed")
            }
        })?;
        let status = response.status().as_u16();
        observe_headers(response.headers());
        let result = parse_response(response, limit).await;
        self.check_cloud_session()?;
        if log_exchange {
            self.diagnostics.record(DiagnosticKind::HttpCompleted {
                status,
                elapsed_ms: started.elapsed().as_millis() as u64,
                code: result
                    .as_ref()
                    .err()
                    .and_then(|error| error.code)
                    .map(error_code_name),
            });
        }
        result
    }

    /// The App-session identity and proof key used to sign the in-band
    /// `SessionProof` carried by SIGMA-I message 3.
    ///
    /// The proof is no longer POSTed through Access: the Host verifies it
    /// against the `ScopedAuthority` staged with message 1. `None` means this
    /// client is not a managed Cloud session (standalone device token), so the
    /// handshake sends an empty message-3 payload.
    pub(crate) fn session_proof_key(&self) -> CoreResult<Option<SessionProofKey>> {
        let Some((session_id, secrets)) = &self.cloud_session else {
            return Ok(None);
        };
        let Some((active_id, proof_key)) = crate::account::native::local_session_proof(secrets)?
        else {
            return Ok(None);
        };
        if active_id != *session_id {
            // The retained proof key belongs to a superseded session; signing
            // with it could never verify against the current authority.
            return Ok(None);
        }
        let document = URL_SAFE_NO_PAD
            .decode(proof_key)
            .map_err(|_| CoreError::AuthenticationRequired)?;
        Ok(Some(SessionProofKey {
            session_id: session_id.clone(),
            proof_key: zeroize::Zeroizing::new(document),
        }))
    }

    /// Read observation authority without extending the watch. Access returns
    /// 204 while the grant, session and Host enrollment are current.
    pub async fn host_authority(&self, host_id: &str) -> Result<(), AccessError> {
        let url = self.endpoint(&["v1", "hosts", host_id, "authority"])?;
        let response = self
            .request(reqwest::Method::GET, url, None)
            .send()
            .await
            .map_err(|_| AccessError::transport("Access authority check failed"))?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(parse_error_response(response, self.response_limit).await)
    }

    pub async fn list_hosts(&self) -> Result<Vec<HostInfo>, AccessError> {
        let (hosts, complete) = self.inspect_hosts().await?;
        if !complete {
            // Callers use this as the whole authorized directory, so a
            // silently partial listing could hide a pinned Host or grant.
            return Err(AccessError::transport("the Host directory is incomplete"));
        }
        Ok(hosts)
    }

    /// Read the authorized Host directory, following Access pagination.
    ///
    /// Access reports `X-Whalerein-Hosts-Truncated: true` and expects the
    /// client to continue with `offset`; a single request silently omits every
    /// Host past the 500-entry page. A truncated page that adds no new Host
    /// (or no Host at all) cannot advance safely and is reported incomplete.
    pub(crate) async fn inspect_hosts(&self) -> Result<(Vec<HostInfo>, bool), AccessError> {
        let mut hosts: Vec<HostInfo> = Vec::new();
        let mut seen: std::collections::HashSet<String> = std::collections::HashSet::new();
        let mut offset = 0usize;
        for _ in 0..HOST_LIST_MAX_PAGES {
            let mut url = self.endpoint(&["v1", "hosts"])?;
            if offset > 0 {
                url.query_pairs_mut()
                    .append_pair("offset", &offset.to_string());
            }
            // Absent keeps the historical complete reading: Access has sent
            // this header since Host-listing pagination, and a pre-pagination
            // Access returned the whole directory. Explicit "false" completes;
            // "true" or a malformed value must be paginated, not trusted.
            let mut truncated = false;
            let list: HostList = self
                .send_observing(
                    self.request(reqwest::Method::GET, url, None),
                    true,
                    |headers| {
                        if let Some(value) = headers.get("X-Whalerein-Hosts-Truncated") {
                            truncated = value != "false";
                        }
                    },
                )
                .await?;
            let returned = list.hosts.len();
            let mut progressed = false;
            for host in list.hosts {
                if seen.insert(host.host_id.clone()) {
                    hosts.push(host);
                    progressed = true;
                }
            }
            if !truncated {
                return Ok((hosts, true));
            }
            if returned == 0 || !progressed {
                return Ok((hosts, false));
            }
            offset = offset.saturating_add(returned);
            if offset > HOST_LIST_MAX_OFFSET {
                return Ok((hosts, false));
            }
        }
        Ok((hosts, false))
    }

    /// Relay a Cloud-issued scoped authority to the Host through Access.
    ///
    /// Access only checks that the caller's verified permit matches the
    /// authority scope and that the grant is live; the Host performs the
    /// authoritative signature and scope check before staging it.
    pub async fn relay_authority(
        &self,
        host_id: &str,
        authority: &[u8],
    ) -> Result<(), AccessError> {
        let url = self.endpoint(&["v1", "hosts", host_id, "authority"])?;
        let body = serde_json::json!({
            "authority": URL_SAFE_NO_PAD.encode(authority),
        });
        let response = self
            .request(reqwest::Method::POST, url, None)
            .json(&body)
            .send()
            .await
            .map_err(|_| AccessError::transport("Access authority relay failed"))?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(parse_error_response(response, self.response_limit).await)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn submit_request(
        &self,
        host_id: &str,
        request: &HostRequest,
    ) -> Result<RequestReceipt, AccessError> {
        let url = self.endpoint(&["v1", "hosts", host_id, "requests"])?;
        let builder = self
            .request(reqwest::Method::POST, url, Some(&request.trace_id))
            .json(request);
        let request_id = request_id_for_log(&request.request_id);
        self.diagnostics
            .record(DiagnosticKind::AccessRequestSubmitting {
                request_id: request_id.clone(),
                request_kind: RequestKind::try_from(request.kind)
                    .map_or("unknown", |kind| kind.as_str_name()),
            });
        let receipt: RequestReceipt = self.send(builder).await?;
        self.diagnostics
            .record(if receipt_matches_request(&receipt, request) {
                DiagnosticKind::AccessRequestAccepted {
                    request_id,
                    status: status_name(receipt.status),
                }
            } else {
                DiagnosticKind::RequestReceiptMismatch { request_id }
            });
        Ok(receipt)
    }

    /// Renew the Access client-poll lease without reading the result.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn heartbeat_request(&self, request_id: &str) -> Result<(), AccessError> {
        let url = self.endpoint(&["v1", "requests", request_id, "heartbeat"])?;
        let response = self
            .request(reqwest::Method::POST, url, None)
            .timeout(Duration::from_secs(2))
            .send()
            .await
            .map_err(|_| AccessError::transport("Access heartbeat failed"))?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await)
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn get_request(&self, request_id: &str) -> Result<RequestState, AccessError> {
        self.read_request(request_id, true, self.response_limit)
            .await
    }

    /// Read one stored result under an exact admitted bound. The JSON envelope
    /// expands the encrypted result body, so the bound includes encoding
    /// overhead while remaining finite before any allocation.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn get_request_with_limit(
        &self,
        request_id: &str,
        result_max_bytes: u64,
    ) -> Result<RequestState, AccessError> {
        let limit =
            https_body_limit(result_max_bytes).min(https_body_limit(self.transport.envelope_bytes));
        self.read_request(request_id, true, limit).await
    }

    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    async fn read_request(
        &self,
        request_id: &str,
        log_exchange: bool,
        limit: usize,
    ) -> Result<RequestState, AccessError> {
        let url = self.endpoint(&["v1", "requests", request_id])?;
        self.send_observing_limit(
            self.request(reqwest::Method::GET, url, None),
            log_exchange,
            |_| {},
            limit,
        )
        .await
    }

    pub(crate) async fn self_status_step(
        &self,
        host_id: &str,
        step: &whalerein_proto::SelfStatusRequest,
    ) -> Result<whalerein_proto::SelfStatus, AccessError> {
        let url = self.endpoint(&["v1", "hosts", host_id, "self-status"])?;
        let envelope = HostRequest {
            host_id: host_id.to_owned(),
            kind: whalerein_proto::RequestKind::SelfStatus as i32,
            protocol_version: whalerein_proto::PROTOCOL_VERSION,
            relay_version: RELAY_EPOCH_V6,
            body: prost::Message::encode_to_vec(step),
            ..Default::default()
        };
        self.send(
            self.request_with_auth(reqwest::Method::POST, url, None, false)
                .timeout(Duration::from_secs(6))
                .json(&envelope),
        )
        .await
    }

    pub async fn delete_device(&self, device_id: &str) -> Result<(), AccessError> {
        let url = self.endpoint(&["v1", "devices", device_id])?;
        let response = self
            .request(reqwest::Method::DELETE, url, None)
            .send()
            .await
            .map_err(|_| AccessError::transport("Access request failed"))?;
        if response.status().is_success() {
            return Ok(());
        }
        Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await)
    }

    /// Fetch Host-owned display metadata with the one-time invitation token.
    ///
    /// The token is sent only to the Access origin this client was built for,
    /// is never persisted or logged, and does not consume the invitation. Any
    /// failure is reported to the caller so pairing can treat the preview as
    /// advisory and continue with empty fields. Response fields are bounded and
    /// sanitized individually; one bad field never fails the preview.
    pub async fn host_directory(
        &self,
        access_url: &str,
        host_id: &str,
        token: &str,
    ) -> Result<HostDirectoryPreview, AccessError> {
        if host_id.is_empty() || token.is_empty() || token.len() > MAX_INVITATION_TOKEN_BYTES {
            return Err(AccessError::protocol("invalid directory request"));
        }
        let url = self.directory_endpoint(access_url, host_id)?;
        for attempt in 0..3 {
            let builder = self
                .request_with_auth(reqwest::Method::GET, url.clone(), None, false)
                .header(AUTHORIZATION, format!("Bearer {token}"))
                .timeout(self.directory_timeout);
            match self
                .send_observing_limit(builder, true, |_| {}, MAX_DIRECTORY_BODY_BYTES)
                .await
            {
                Err(error) if error.is_retryable_transport() && attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                Ok(directory) => return Ok(HostDirectoryPreview::bounded(directory)),
                Err(error) => return Err(error),
            }
        }
        Err(AccessError::timeout())
    }

    /// Refuse to send the invitation token to any origin or prefix other than
    /// the one this client was opened for.
    fn directory_endpoint(&self, access_url: &str, host_id: &str) -> Result<Url, AccessError> {
        let requested =
            Url::parse(access_url).map_err(|_| AccessError::protocol("invalid Access URL"))?;
        if requested.scheme() != self.base.scheme()
            || requested.host_str() != self.base.host_str()
            || requested.port_or_known_default() != self.base.port_or_known_default()
            || requested.path().trim_end_matches('/') != self.base.path().trim_end_matches('/')
        {
            return Err(AccessError::protocol(
                "Access URL does not match the client",
            ));
        }
        self.endpoint(&["v1", "hosts", host_id, "directory"])
    }

    pub async fn pair_claim(
        &self,
        claim: &PairingClaimRequest,
    ) -> Result<PairingClaimResponse, AccessError> {
        let url = self.endpoint(&["v1", "pairing", "claims"])?;
        // First-registration claims authenticate with the one-time token in the
        // body; the device transport token does not exist yet.
        for attempt in 0..3 {
            let builder = self
                .request_with_auth(reqwest::Method::POST, url.clone(), None, false)
                .json(claim);
            match self.send(builder).await {
                Err(error) if error.is_retryable_transport() && attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                result => return result,
            }
        }
        Err(AccessError::timeout())
    }

    pub(crate) async fn cloud_pairing_outcome(
        &self,
        host: &str,
        operation: &str,
    ) -> Result<(CloudPairingState, String), AccessError> {
        #[derive(serde::Deserialize)]
        struct Outcome {
            state: CloudPairingState,
            #[serde(default, rename = "grantId")]
            grant_id: String,
        }
        let url = self.endpoint(&["v1", "external", "hosts", host, "pairings", operation])?;
        let outcome: Outcome = self
            .send(self.request(reqwest::Method::GET, url, None))
            .await?;
        Ok((outcome.state, outcome.grant_id))
    }

    pub async fn pair_cloud_claim(
        &self,
        authorization: &whalerein_proto::ExternalAuthorization,
        claim: &PairingClaimRequest,
    ) -> Result<PairingClaimResponse, AccessError> {
        #[derive(serde::Serialize)]
        struct Request<'a> {
            authorization: &'a whalerein_proto::ExternalAuthorization,
            claim: &'a PairingClaimRequest,
        }
        let url = self.endpoint(&["v1", "enrollments", "devices", "pairing"])?;
        let request = Request {
            authorization,
            claim,
        };
        for attempt in 0..3 {
            let builder = self
                .request(reqwest::Method::POST, url.clone(), None)
                .json(&request);
            match self.send(builder).await {
                Err(error) if error.is_retryable_transport() && attempt < 2 => {
                    tokio::time::sleep(Duration::from_millis(100)).await;
                }
                result => return result,
            }
        }
        Err(AccessError::timeout())
    }

    /// Poll one request until it reaches a terminal status (or `host_accepted`
    /// when requested, for control commands).
    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub async fn wait_for_request(
        &self,
        request: &HostRequest,
        allow_host_accepted: bool,
    ) -> CoreResult<RequestState> {
        let deadline = now_unix_ms() + self.request_timeout.as_millis() as i64;
        let started = std::time::Instant::now();
        let logged_request_id = request_id_for_log(&request.request_id);
        let mut polls = 0u32;
        let mut transport_failed = false;
        let result = loop {
            polls = polls.saturating_add(1);
            let limit = request
                .transport
                .as_ref()
                .map_or(self.response_limit, |transport| {
                    https_body_limit(transport.result_max_bytes)
                        .min(https_body_limit(self.transport.envelope_bytes))
                });
            match self.read_request(&request.request_id, false, limit).await {
                Ok(state) => {
                    self.validate_request_state(request, &state)?;
                    if transport_failed {
                        transport_failed = false;
                        self.diagnostics
                            .record(DiagnosticKind::AccessRequestPollRecovered {
                                request_id: logged_request_id.clone(),
                                polls,
                            });
                    }
                    let status = OnlineStatus::try_from(state.status).unwrap_or_default();
                    let proven = is_terminal(state.status)
                        || (allow_host_accepted && status == OnlineStatus::HostAccepted);
                    if proven {
                        break Ok(state);
                    }
                }
                Err(error) if error.is_retryable_transport() => {
                    if !transport_failed {
                        transport_failed = true;
                        self.diagnostics
                            .record(DiagnosticKind::AccessRequestPollFailed {
                                request_id: logged_request_id.clone(),
                                code: CoreError::from(error.clone()).code(),
                                polls,
                            });
                    }
                }
                Err(error) => break Err(error.into()),
            }
            let remaining_ms = deadline - now_unix_ms();
            if remaining_ms <= 0 {
                break Err(CoreError::Timeout);
            }
            // A wait observes an authoritative status with the short fixed
            // cadence. Growing backoff could miss a result returned just
            // before the overall deadline; foreground commands use scoped
            // notifications instead of this loop.
            tokio::time::sleep(self.poll_interval).await;
        };

        let request_id = logged_request_id;
        let elapsed_ms = started.elapsed().as_millis() as u64;
        self.diagnostics.record(match &result {
            Ok(state) if state.status != OnlineStatus::Unknown as i32 => {
                DiagnosticKind::AccessRequestObserved {
                    request_id,
                    status: status_name(state.status),
                    polls,
                    elapsed_ms,
                }
            }
            _ => DiagnosticKind::AccessRequestUnconfirmed {
                request_id,
                code: result.as_ref().err().map_or("unknown", CoreError::code),
                polls,
                elapsed_ms,
            },
        });
        result
    }

    /// One authoritative status read for a foreground wait. The caller decides
    /// whether the returned status is a proven outcome.
    #[cfg(any(test, feature = "test-support"))]
    #[allow(dead_code)]
    pub(crate) async fn read_request_authoritative(
        &self,
        request: &HostRequest,
    ) -> Result<RequestState, AccessError> {
        let limit = request
            .transport
            .as_ref()
            .map_or(self.response_limit, |transport| {
                https_body_limit(transport.result_max_bytes)
                    .min(https_body_limit(self.transport.envelope_bytes))
            });
        self.read_request(&request.request_id, true, limit).await
    }

    pub(crate) fn validate_request_state(
        &self,
        request: &HostRequest,
        state: &RequestState,
    ) -> CoreResult<()> {
        if state.request_id == request.request_id
            && state.host_id == request.host_id
            && state.device_id == request.device_id
            && state.command_id == request.command_id
        {
            return Ok(());
        }
        self.diagnostics
            .record(DiagnosticKind::RequestStateMismatch {
                request_id: request_id_for_log(&request.request_id),
            });
        Err(CoreError::Security(
            "request status identity mismatch".into(),
        ))
    }
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
fn status_name(status: i32) -> &'static str {
    OnlineStatus::try_from(status).map_or("unknown", |status| status.as_str_name())
}

pub(crate) fn receipt_matches_request(receipt: &RequestReceipt, request: &HostRequest) -> bool {
    receipt.request_id == request.request_id && receipt.command_id == request.command_id
}

#[cfg(any(test, feature = "test-support"))]
#[allow(dead_code)]
pub fn is_terminal(status: i32) -> bool {
    matches!(
        OnlineStatus::try_from(status).unwrap_or(OnlineStatus::Unspecified),
        OnlineStatus::HostOffline
            | OnlineStatus::Rejected
            | OnlineStatus::Succeeded
            | OnlineStatus::Failed
            | OnlineStatus::Unknown
    )
}

const MAX_ERROR_BODY_BYTES: usize = 64 * 1024;
const HTTP_OVERHEAD_BYTES: u64 = 1024 * 1024;

pub(crate) fn https_body_limit(result_max_bytes: u64) -> usize {
    let encoded = result_max_bytes
        .saturating_mul(4)
        .div_ceil(3)
        .saturating_add(HTTP_OVERHEAD_BYTES);
    usize::try_from(encoded).unwrap_or(usize::MAX)
}

fn response_too_large() -> AccessError {
    AccessError {
        kind: AccessErrorKind::Protocol,
        status: None,
        code: Some(ErrorCode::PayloadTooLarge),
        message: "Access response exceeds the configured transport budget".into(),
        reason: String::new(),
        meter: None,
        reset_at: None,
        retry_after_ms: None,
    }
}

async fn read_bounded(
    mut response: reqwest::Response,
    limit: usize,
) -> Result<Vec<u8>, AccessError> {
    if response
        .content_length()
        .is_some_and(|length| length > limit as u64)
    {
        return Err(response_too_large());
    }
    let mut bytes = Vec::new();
    while let Some(chunk) = response
        .chunk()
        .await
        .map_err(|_| AccessError::transport("Access response could not be read"))?
    {
        if bytes.len().saturating_add(chunk.len()) > limit {
            return Err(response_too_large());
        }
        bytes.extend_from_slice(&chunk);
    }
    Ok(bytes)
}

async fn parse_response<T: DeserializeOwned>(
    response: reqwest::Response,
    limit: usize,
) -> Result<T, AccessError> {
    if !response.status().is_success() {
        return Err(parse_error_response(response, MAX_ERROR_BODY_BYTES).await);
    }
    let bytes = read_bounded(response, limit).await?;
    crate::api::decode_json(&bytes)
}

async fn parse_error_response(response: reqwest::Response, limit: usize) -> AccessError {
    let status = response.status();
    let bytes = read_bounded(response, limit).await.unwrap_or_default();
    parse_error_body(status, &bytes)
}

/// Forgiving proto3 JSON error body.
///
/// Access may add fields next to the documented `ErrorResponse` (the quota
/// refusal carries `meter` and `resetAt`), and a quota reason has no
/// `ErrorCode` numeric value. Deserializing the strict protobuf JSON type would
/// discard the whole body, so each stable field is read independently. A
/// malformed field is ignored, never fatal: the caller still receives one
/// HTTP-shaped Access error instead of a protocol failure.
fn parse_error_body(status: StatusCode, bytes: &[u8]) -> AccessError {
    let body = serde_json::from_slice::<serde_json::Value>(bytes)
        .ok()
        .filter(serde_json::Value::is_object);
    let field = |name: &str| body.as_ref().and_then(|body| body.get(name));
    let string_field = |name: &str| field(name).and_then(serde_json::Value::as_str);
    let code = field("code").and_then(json_error_code);
    let message = string_field("message").unwrap_or_default();
    let reason = string_field("reason").unwrap_or_default().to_owned();
    let meter = bounded_protocol_field(string_field("meter"));
    let reset_at = bounded_protocol_field(string_field("resetAt"));
    let message = if message.is_empty() {
        if body.is_some() {
            sanitize_message(String::new())
        } else {
            default_status_message(status)
        }
    } else {
        sanitize_message(message.to_owned())
    };
    // A quota block names the shared `quota_exhausted` code, never the generic
    // 429 rate-limit fallback, so diagnostics report the same fact as the
    // WebSocket request lanes.
    let code = if reason == QUOTA_EXHAUSTED_REASON {
        Some(ErrorCode::QuotaExhausted)
    } else {
        code.or_else(|| status_to_error_code(status))
    };
    AccessError {
        kind: AccessErrorKind::Http,
        status: Some(status.as_u16()),
        code,
        message,
        reason,
        meter,
        reset_at,
        retry_after_ms: None,
    }
}

/// A proto3 JSON enum may arrive as its stable name; older peers may send the
/// numeric value. An unknown name (for example `quota_exhausted`) is not an
/// error here: the status fallback and the separate `reason` remain available.
/// `quota_exhausted` is a registered code and resolves like any other.
fn json_error_code(value: &serde_json::Value) -> Option<ErrorCode> {
    match value {
        serde_json::Value::String(name) => ErrorCode::from_str_name(&name.to_ascii_lowercase()),
        serde_json::Value::Number(number) => number
            .as_i64()
            .and_then(|number| i32::try_from(number).ok())
            .and_then(|number| ErrorCode::try_from(number).ok()),
        _ => None,
    }
}

/// Bound a protocol-supplied display field without interpreting it. The reset
/// instant is kept verbatim so an unparsable value still reaches the caller.
fn bounded_protocol_field(value: Option<&str>) -> Option<String> {
    value
        .filter(|text| {
            !text.is_empty()
                && text.len() <= 200
                && !text.chars().any(|character| character.is_control())
        })
        .map(str::to_owned)
}

fn sanitize_message(message: String) -> String {
    // Access error messages are diagnostic only. Cap the length so an
    // unexpectedly large body cannot flood CLI output.
    let mut message = message.replace(['\n', '\r'], " ");
    crate::util::truncate_utf8(&mut message, 200);
    if message.is_empty() {
        "request failed".into()
    } else {
        message
    }
}

fn default_status_message(status: StatusCode) -> String {
    format!("Access returned HTTP {}", status.as_u16())
}

pub fn status_to_error_code(status: StatusCode) -> Option<ErrorCode> {
    Some(match status.as_u16() {
        400 | 422 => ErrorCode::InvalidArgument,
        401 => ErrorCode::Unauthorized,
        403 => ErrorCode::Forbidden,
        404 => ErrorCode::NotFound,
        409 => ErrorCode::Conflict,
        410 => ErrorCode::Expired,
        429 => ErrorCode::RateLimited,
        500..=599 => ErrorCode::Unavailable,
        _ => return None,
    })
}

#[cfg(test)]
mod tests;

#[cfg(test)]
mod transport_tests;

#[cfg(test)]
mod relay_tests;

#[cfg(test)]
mod session_proof_tests;

#[cfg(test)]
mod directory_tests;
