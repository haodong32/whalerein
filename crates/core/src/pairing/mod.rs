//! Pairing: `whalerein://pair` URI parsing and the SIGMA-I state machine.
//!
//! The fingerprint shown to the user is always computed from the hybrid remote
//! static key. Values reported by Access are deliberately ignored.

use base64::Engine;
use prost::Message;
use whalerein_proto::{
    Capability, CapabilitySet, IdKind, PairingClaimRequest, PairingClaimResponse, PairingFinish,
    PairingHello, PairingHelloReply, PairingPhase,
};

use crate::security::{pairing_prologue, SecurityError, StaticIdentity};
use crate::util::{format_fingerprint, normalize_fingerprint, random_id, sha256_hex};
use whalerein_crypto::{AuthenticatedResponder, EphemeralSeed, HybridIdentity, Initiator};

pub const PROTOCOL_VERSION: u32 = whalerein_proto::PROTOCOL_VERSION;
pub const PAIRING_URI_VERSION: &str = "1";

/// Parsed pairing invitation. The token is retained for FINISH and is never
/// rendered by `Debug`.
#[derive(Clone)]
pub struct PairingUri {
    pub access_url: url::Url,
    /// Optional `ws=` override from the invitation.
    pub ws_url: Option<String>,
    pub host_id: String,
    pub token: String,
    pub token_hash_hex: String,
    /// Optional out-of-band Host fingerprint carried by the invitation (`fp=`)
    /// and normalized to lowercase hex.
    ///
    /// A QR code is an authenticated out-of-band channel, so a pinned value lets
    /// Core verify the Noise responder without a second manual comparison. It is
    /// only trusted over a transport that already authenticates the relay: a
    /// plaintext `http://`/`ws://` invitation can be rewritten in flight, so a
    /// value delivered that way is ignored and the shell prompts as before.
    pub expected_fingerprint: Option<String>,
}

impl std::fmt::Debug for PairingUri {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingUri")
            .field("access_url", &self.access_url.as_str())
            .field("ws_url", &self.ws_url)
            .field("host_id", &self.host_id)
            .field("expected_fingerprint", &self.expected_fingerprint)
            .field("token", &"<redacted>")
            .finish()
    }
}

/// Normalized hybrid fingerprint is the lowercase hex SHA-256 of the peer key.
const FINGERPRINT_HEX_LEN: usize = 64;

impl PairingUri {
    /// Whether the invitation names plaintext HTTP or a plaintext WebSocket
    /// relay. Mirrors [`invitation_preflight`]'s `is_insecure_http` without a
    /// second parse.
    pub fn is_insecure_transport(&self) -> bool {
        self.access_url.scheme() == "http"
            || self
                .ws_url
                .as_deref()
                .is_some_and(|value| value.to_ascii_lowercase().starts_with("ws://"))
    }

    /// The out-of-band fingerprint Core may confirm without a shell prompt.
    ///
    /// `None` means the shell must ask the user: either the link predates the
    /// `fp` parameter or it was delivered over a transport that cannot protect
    /// it. The returned value is already normalized.
    pub fn auto_confirm_fingerprint(&self) -> Option<&str> {
        self.expected_fingerprint
            .as_deref()
            .filter(|_| !self.is_insecure_transport())
    }
}

#[derive(Debug, thiserror::Error, PartialEq, Eq)]
pub enum PairingError {
    #[error("invalid pairing URI")]
    InvalidUri,
    #[error("unsupported pairing URI version")]
    UnsupportedVersion,
    #[error("pairing is in the wrong state")]
    InvalidState,
    #[error("pairing was cancelled")]
    Cancelled,
    #[error("host fingerprint does not match")]
    FingerprintMismatch,
    #[error("protocol version incompatible")]
    ProtocolIncompatible,
    #[error("pairing response does not match this claim")]
    ResponseMismatch,
    #[error("hybrid pairing handshake failed")]
    Handshake,
    #[error("device key reported by Access does not match")]
    DeviceKeyMismatch,
    #[error("pairing Host grant identity is invalid")]
    InvalidGrantId,
}

impl From<whalerein_crypto::CryptoError> for PairingError {
    fn from(error: whalerein_crypto::CryptoError) -> Self {
        Self::from(SecurityError::from(error))
    }
}

impl From<SecurityError> for PairingError {
    fn from(_: SecurityError) -> Self {
        PairingError::Handshake
    }
}

/// Maximum accepted invitation text. A real URI is a few hundred bytes; the
/// bound keeps a pasted document from becoming an allocation or log problem.
const MAX_PAIRING_URI_BYTES: usize = 8192;
const MAX_PAIRING_TOKEN_BYTES: usize = 512;

/// Hard ceiling for the Host-assigned grant identity. Access enforces the same
/// 128-byte bound for a claimed grant; Core keeps the value opaque and only
/// checks that it is a bounded, topic-safe token.
pub const MAX_HOST_GRANT_ID_BYTES: usize = 128;

/// A Host-owned grant identity is opaque, but it must stay one token: ASCII
/// alphanumerics plus `_`, `.`, `:` and `-`, at most 128 bytes. That matches the
/// cross-component resource-id contract and rejects separators, control
/// characters, wildcards and empty values.
pub fn is_valid_host_grant_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_HOST_GRANT_ID_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'_' | b'.' | b':' | b'-'))
}

/// Host ids are opaque routing labels embedded in WebSocket channels, the Host
/// bearer credential and HTTP path segments. They follow the shared routing
/// alphabet: printable ASCII without the channel delimiters ("/", "#", "+",
/// "*"), the canonical "|" separator, the bearer ":" delimiter or path-unsafe
/// "."/".."/"\\" segments, bounded to the shared 200 bytes. There is deliberately
/// no narrower local cap: Cloud and Access both accept 200-byte Host ids, so a
/// shorter Core cap would make a valid Host un-pairable. Reject rather than trim:
/// a silently changed id would pair a different Host.
fn valid_pairing_host_id(value: &str) -> bool {
    whalerein_proto::validate_id(IdKind::Host, value).is_ok()
}

/// Access issues a 32-byte base64url token. Bounding the alphabet here also
/// prevents a pasted binary/large string from being hashed and sent.
fn valid_pairing_token(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= MAX_PAIRING_TOKEN_BYTES
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || byte == b'-' || byte == b'_')
}

/// Parse `whalerein://pair?v=1&access=<url>&host=<id>&token=<token>`.
///
/// Surrounding whitespace and a UTF-8 BOM are tolerated because chat clients
/// add them when a user copies a link. Field values are never trimmed.
pub fn parse_pairing_uri(value: &str) -> Result<PairingUri, PairingError> {
    let value =
        value.trim_matches(|character: char| character.is_whitespace() || character == '\u{feff}');
    if value.is_empty() || value.len() > MAX_PAIRING_URI_BYTES {
        return Err(PairingError::InvalidUri);
    }
    let url = url::Url::parse(value).map_err(|_| PairingError::InvalidUri)?;
    if url.scheme() != "whalerein" || url.host_str() != Some("pair") {
        return Err(PairingError::InvalidUri);
    }
    if !url.username().is_empty() || url.password().is_some() {
        return Err(PairingError::InvalidUri);
    }

    let mut version: Option<String> = None;
    let mut access: Option<String> = None;
    let mut host: Option<String> = None;
    let mut token: Option<String> = None;
    let mut ws: Option<String> = None;
    let mut fp: Option<String> = None;
    for (key, value) in url.query_pairs() {
        let slot = match key.as_ref() {
            "v" => &mut version,
            "access" => &mut access,
            "host" => &mut host,
            "token" => &mut token,
            "ws" => &mut ws,
            "fp" => &mut fp,
            _ => continue,
        };
        if slot.is_some() {
            return Err(PairingError::InvalidUri);
        }
        *slot = Some(value.into_owned());
    }

    if version.as_deref() != Some(PAIRING_URI_VERSION) {
        return Err(PairingError::UnsupportedVersion);
    }
    let access = access.ok_or(PairingError::InvalidUri)?;
    let host_id = host.ok_or(PairingError::InvalidUri)?;
    let token = token.ok_or(PairingError::InvalidUri)?;
    if !valid_pairing_host_id(&host_id) || !valid_pairing_token(&token) {
        return Err(PairingError::InvalidUri);
    }
    // An `fp` value is either a complete, well-formed fingerprint pin or a
    // corrupt link. It is never silently downgraded to "no pin": a QR that lost
    // characters must fail closed instead of falling back to a manual
    // comparison the user did not expect.
    let expected_fingerprint = match fp {
        Some(value) => {
            let normalized = normalize_fingerprint(&value);
            if normalized.len() != FINGERPRINT_HEX_LEN {
                return Err(PairingError::InvalidUri);
            }
            Some(normalized)
        }
        None => None,
    };

    let access_url =
        whalerein_endpoint::parse_raw(&access).map_err(|_| PairingError::InvalidUri)?;
    // Validate with the Standalone transport policy (plaintext allowed on any
    // host) on the normalized URL that will be stored. Invitation pairing is
    // Standalone-only, and the Cloud rule would reject a self-hosted LAN
    // deployment before the preflight could even report its HTTP warning. A
    // profile this parser accepted but configuration validation later refused
    // would fail only after pairing side effects had begun, so the same policy
    // is used at both points.
    let access_url = crate::api::config::persisted_access_url_with_policy(
        access_url.as_str(),
        whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
    )
    .map_err(|_| PairingError::InvalidUri)?;
    let ws_url = match ws {
        Some(value) => {
            // An invitation names a WebSocket endpoint, never an HTTP URL.
            let parsed_ws = whalerein_endpoint::parse_websocket_url_with_policy(
                &value,
                whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
            )
            .map_err(|_| PairingError::InvalidUri)?;
            // Bind `ws=` to the invitation's own Access host (with single
            // trailing-dot equivalence) and forbid scheme downgrades so an
            // invitation cannot redirect a device credential to another host.
            // Loopback endpoints may use distinct ports for local test harnesses.
            if whalerein_endpoint::downgrade_conflict(&parsed_ws, &access_url) {
                return Err(PairingError::InvalidUri);
            }
            let access_host = access_url
                .host_str()
                .map(|h| h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase());
            let ws_host = parsed_ws
                .host_str()
                .map(|h| h.strip_suffix('.').unwrap_or(h).to_ascii_lowercase());
            if access_host != ws_host || ws_host.is_none() {
                return Err(PairingError::InvalidUri);
            }
            let both_loopback = ws_host
                .as_deref()
                .is_some_and(whalerein_endpoint::is_loopback_host);
            let default_scheme_upgrade = access_url.scheme() == "http"
                && parsed_ws.scheme() == "wss"
                && access_url.port().is_none()
                && parsed_ws.port().is_none();
            if !both_loopback
                && !default_scheme_upgrade
                && parsed_ws.port_or_known_default() != access_url.port_or_known_default()
            {
                return Err(PairingError::InvalidUri);
            }
            Some(value)
        }
        None => None,
    };
    // The derived WebSocket endpoint always uses `/v1/ws`; a path-bearing
    // public URL is only coherent when the invitation names the WS endpoint.
    if access_url.path() != "/" && ws_url.is_none() {
        return Err(PairingError::InvalidUri);
    }
    let token_hash_hex = sha256_hex(token.as_bytes());

    Ok(PairingUri {
        access_url,
        ws_url,
        host_id,
        token,
        token_hash_hex,
        expected_fingerprint,
    })
}

/// Preflight one invitation without any I/O or instance mutation.
///
/// A shell calls this before starting a pairing attempt: it parses the link,
/// reports the canonical origin and its plaintext/local-network flags, and
/// compares it with the origin this instance is already bound to. It never
/// creates instance state, reads a secret or contacts Access.
pub fn invitation_preflight(
    uri: &str,
    bound_access_url: Option<&str>,
) -> crate::api::CoreResult<crate::api::InvitationPreflight> {
    let parsed = parse_pairing_uri(uri).map_err(crate::api::CoreError::from_invitation_parse)?;
    let access_origin = whalerein_endpoint::canonical_origin(parsed.access_url.clone());
    let host = parsed.access_url.host_str().unwrap_or_default();
    let conflicts_with_bound_origin = bound_access_url.and_then(|bound| {
        if crate::api::config::same_access_origin(parsed.access_url.as_str(), bound) {
            return None;
        }
        let bound_url = crate::api::config::persisted_access_url_with_policy(
            bound,
            whalerein_endpoint::TransportSecurityPolicy::StandaloneFlexible,
        )
        .ok()?;
        Some(
            whalerein_endpoint::canonical_origin(bound_url)
                .as_str()
                .to_owned(),
        )
    });
    let ws_is_plaintext = parsed
        .ws_url
        .as_deref()
        .is_some_and(|value| value.to_ascii_lowercase().starts_with("ws://"));
    Ok(crate::api::InvitationPreflight {
        access_origin: access_origin.as_str().to_owned(),
        host_id: parsed.host_id,
        is_insecure_http: access_origin.scheme() == "http" || ws_is_plaintext,
        is_local_network: whalerein_endpoint::is_local_network_host(host),
        conflicts_with_bound_origin,
    })
}

pub fn default_capabilities() -> CapabilitySet {
    CapabilitySet {
        capabilities: vec![
            Capability::Sessions as i32,
            Capability::Events as i32,
            Capability::Messages as i32,
            Capability::Approvals as i32,
            Capability::Interrupt as i32,
            Capability::Sync as i32,
            Capability::Snapshot as i32,
        ],
        protocol_version: PROTOCOL_VERSION,
    }
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub enum PairingState {
    AwaitingHello,
    AwaitingConfirmation,
    Confirmed,
    AwaitingFinish,
    Complete,
    Cancelled,
    Failed,
}

/// What the user is asked to confirm after HELLO.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingConfirmation {
    pub host_id: String,
    pub access_url: String,
    pub fingerprint: String,
    pub fingerprint_display: String,
}

/// User decision bound to the authenticated hybrid fingerprint.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PairingDecision {
    pub approve: bool,
    pub expected_fingerprint: Option<String>,
}

impl PairingDecision {
    pub fn approve() -> Self {
        Self {
            approve: true,
            expected_fingerprint: None,
        }
    }

    pub fn reject() -> Self {
        Self {
            approve: false,
            expected_fingerprint: None,
        }
    }

    pub fn expect(fingerprint: impl Into<String>) -> Self {
        Self {
            approve: true,
            expected_fingerprint: Some(fingerprint.into()),
        }
    }
}

/// Resolve the decision for one authenticated HELLO.
///
/// An invitation that pins the Host key over an authenticated transport is
/// confirmed directly from the out-of-band QR value: the pin is exactly the
/// manual comparison the user would otherwise make, so no shell prompt is
/// emitted. Every other invitation (no pin, or a plaintext relay that could have
/// rewritten it) asks the shell exactly as before.
pub(crate) fn resolve_pairing_decision<F>(
    uri: &PairingUri,
    prompt: &crate::api::PairingPrompt,
    decide: F,
) -> PairingDecision
where
    F: FnOnce(&crate::api::PairingPrompt) -> PairingDecision,
{
    match uri.auto_confirm_fingerprint() {
        Some(expected) => PairingDecision::expect(expected.to_owned()),
        None => decide(prompt),
    }
}

/// Confirmed FINISH result. The token was generated locally before submission
/// and is retained only in SecretStore; it is never logged.
pub struct PairingCompletion {
    pub host_id: String,
    pub device_id: String,
    pub host_fingerprint: String,
    pub device_token: String,
    /// Host-assigned opaque grant identity committed by this pairing. Empty
    /// for a Host that predates Host-owned grants; never derived from a label.
    pub grant_id: String,
}

impl std::fmt::Debug for PairingCompletion {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingCompletion")
            .field("host_id", &self.host_id)
            .field("device_id", &self.device_id)
            .field("host_fingerprint", &self.host_fingerprint)
            .field("device_token", &"<redacted>")
            .field(
                "grant_id",
                &if self.grant_id.is_empty() {
                    "<absent>"
                } else {
                    "<opaque>"
                },
            )
            .finish()
    }
}

/// Client side of one pairing claim.
pub struct PairingInitiator {
    session: Option<Initiator>,
    authenticated: Option<AuthenticatedResponder>,
    identity: std::sync::Arc<HybridIdentity>,
    host_id: String,
    device_id: String,
    claim_id: String,
    token: String,
    device_token: String,
    access_url: String,
    protocol_version: u32,
    fingerprint: Option<String>,
    public_key: [u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN],
    state: PairingState,
}

impl std::fmt::Debug for PairingInitiator {
    fn fmt(&self, f: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        f.debug_struct("PairingInitiator")
            .field("host_id", &self.host_id)
            .field("device_id", &self.device_id)
            .field("claim_id", &self.claim_id)
            .field("state", &self.state)
            .finish_non_exhaustive()
    }
}

/// Why a FINISH response cannot be accepted.
///
/// The standalone initiator and the Cloud flow must apply exactly the same
/// checks; each caller keeps its own error mapping and persistence.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub(crate) enum FinishRejection {
    Claim,
    Host,
    Device,
    Phase,
    Protocol,
    DeviceKey,
    Token,
    GrantId,
}

impl FinishRejection {
    pub(crate) fn pairing_error(self) -> PairingError {
        match self {
            Self::Claim | Self::Host | Self::Device | Self::Phase | Self::Token => {
                PairingError::ResponseMismatch
            }
            Self::Protocol => PairingError::ProtocolIncompatible,
            Self::DeviceKey => PairingError::DeviceKeyMismatch,
            Self::GrantId => PairingError::InvalidGrantId,
        }
    }
}

/// Validate a FINISH response against the retained expectation and return the
/// committed Host grant identity.
///
/// Both pairing modes call this so the security checks (claim/host/device
/// binding, protocol version, device key, device token, grant shape) cannot
/// drift; they keep their own persistence and error surfaces.
pub(crate) fn validate_finish_reply(
    response: &PairingClaimResponse,
    claim_id: &str,
    host_id: &str,
    device_id: &str,
    device_public_key: &[u8],
    device_token: &str,
) -> Result<String, FinishRejection> {
    if response.claim_id != claim_id {
        return Err(FinishRejection::Claim);
    }
    if response.host_id != host_id {
        return Err(FinishRejection::Host);
    }
    if response.device_id != device_id {
        return Err(FinishRejection::Device);
    }
    if response.phase != PairingPhase::Finish as i32
        && response.phase != PairingPhase::Status as i32
    {
        return Err(FinishRejection::Phase);
    }
    // WIRE treats 0/absent as an old peer that must upgrade, not as a
    // compatible version. Accepting it would silently pair across a contract
    // the peer never proved.
    if response.protocol_version != PROTOCOL_VERSION {
        return Err(FinishRejection::Protocol);
    }
    if !matches_device_key(response, device_public_key) {
        return Err(FinishRejection::DeviceKey);
    }
    if response.device_token != device_token {
        return Err(FinishRejection::Token);
    }
    if !is_valid_host_grant_id(&response.grant_id) {
        return Err(FinishRejection::GrantId);
    }
    Ok(response.grant_id.clone())
}

/// Compare two Host fingerprint hex strings as the same identity.
///
/// Config validation accepts uppercase hex pins while Access and the
/// authenticated transcript emit lowercase; a legacy or manual uppercase pin
/// must not be mistaken for a changed Host.
pub(crate) fn fingerprints_match(left: &str, right: &str) -> bool {
    normalize_fingerprint(left) == normalize_fingerprint(right)
}

pub(crate) fn matches_device_key(response: &PairingClaimResponse, expected: &[u8]) -> bool {
    expected.len() == whalerein_crypto::HYBRID_PUBLIC_KEY_LEN
        && response.device_public_key == expected[..32]
        && response.device_pq_public_key == expected[32..]
}

const MAX_DISPLAY_NAME_CHARS: usize = 64;

/// Keep an allowlisted OS token. Anything else becomes an empty label.
fn sanitize_os(value: &str) -> String {
    let text = value.trim().to_ascii_lowercase();
    match text.as_str() {
        "linux" | "macos" | "ios" | "freebsd" | "dragonfly" | "netbsd" | "openbsd" | "solaris"
        | "android" | "windows" => text,
        _ => String::new(),
    }
}

/// Trim, drop C0 controls and DEL, then keep at most 64 code points.
fn sanitize_display_name(value: &str) -> String {
    let stripped: String = value
        .chars()
        .filter(|ch| {
            let code = u32::from(*ch);
            code > 0x1F && code != 0x7F
        })
        .collect();
    stripped
        .trim()
        .chars()
        .take(MAX_DISPLAY_NAME_CHARS)
        .collect::<String>()
        .trim()
        .to_owned()
}

pub(crate) struct PairingReplay<'a> {
    pub claim_id: &'a str,
    pub ephemeral_seed: &'a [u8; 32],
    pub device_nonce: &'a str,
    pub device_token: &'a str,
}

impl PairingInitiator {
    /// Start the flow and produce the HELLO claim.
    #[cfg(test)]
    pub fn start(
        uri: &PairingUri,
        device_id: impl Into<String>,
        identity: &StaticIdentity,
        capabilities: CapabilitySet,
    ) -> Result<(Self, PairingClaimRequest), PairingError> {
        Self::start_named(uri, device_id, identity, capabilities, "")
    }

    /// Start the flow and carry a sanitized display name inside HELLO.
    pub fn start_named(
        uri: &PairingUri,
        device_id: impl Into<String>,
        identity: &StaticIdentity,
        capabilities: CapabilitySet,
        display_name: impl AsRef<str>,
    ) -> Result<(Self, PairingClaimRequest), PairingError> {
        Self::start_inner(
            uri,
            device_id.into(),
            identity,
            capabilities,
            display_name.as_ref(),
            None,
        )
    }

    pub(crate) fn start_replayable(
        uri: &PairingUri,
        device_id: &str,
        identity: &StaticIdentity,
        replay: PairingReplay<'_>,
    ) -> Result<(Self, PairingClaimRequest), PairingError> {
        Self::start_inner(
            uri,
            device_id.to_owned(),
            identity,
            default_capabilities(),
            "",
            Some(replay),
        )
    }

    fn start_inner(
        uri: &PairingUri,
        device_id: String,
        identity: &StaticIdentity,
        capabilities: CapabilitySet,
        display_name: &str,
        replay: Option<PairingReplay<'_>>,
    ) -> Result<(Self, PairingClaimRequest), PairingError> {
        let claim_id = replay
            .as_ref()
            .map(|value| value.claim_id.to_owned())
            .unwrap_or_else(|| random_id(16));
        let prologue = pairing_prologue(&uri.host_id, &uri.token_hash_hex, &claim_id);
        let ephemeral_seed = if let Some(replay) = &replay {
            EphemeralSeed::try_from(replay.ephemeral_seed.as_slice())?
        } else {
            EphemeralSeed::generate()?
        };

        let hello = PairingHello {
            device_id: device_id.clone(),
            host_id: uri.host_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            capabilities: Some(capabilities),
            device_nonce: replay
                .as_ref()
                .map(|value| value.device_nonce.to_owned())
                .unwrap_or_else(|| random_id(16)),
            display_name: sanitize_display_name(display_name),
            os: sanitize_os(std::env::consts::OS),
        };
        let (session, handshake_message) =
            Initiator::start(&prologue, &hello.encode_to_vec(), &ephemeral_seed)?;

        let request = PairingClaimRequest {
            token: uri.token.clone(),
            claim_id: claim_id.clone(),
            phase: PairingPhase::Hello as i32,
            handshake_message,
            device_id: device_id.clone(),
            protocol_version: PROTOCOL_VERSION,
            confirmed: false,
            device_token: String::new(),
        };

        Ok((
            Self {
                session: Some(session),
                authenticated: None,
                identity: identity.signing_handle(),
                host_id: uri.host_id.clone(),
                device_id,
                claim_id,
                token: uri.token.clone(),
                device_token: replay
                    .map(|value| value.device_token.to_owned())
                    .unwrap_or_else(|| {
                        base64::engine::general_purpose::URL_SAFE_NO_PAD
                            .encode(crate::util::random_bytes(32))
                    }),
                access_url: uri.access_url.to_string(),
                protocol_version: PROTOCOL_VERSION,
                fingerprint: None,
                public_key: *identity.public_key(),
                state: PairingState::AwaitingHello,
            },
            request,
        ))
    }

    #[cfg(test)]
    pub fn state(&self) -> PairingState {
        self.state
    }

    #[cfg(test)]
    pub fn claim_id(&self) -> &str {
        &self.claim_id
    }

    /// Verify Msg 2 and display the authenticated hybrid fingerprint.
    pub fn accept_hello(
        &mut self,
        response: &PairingClaimResponse,
    ) -> Result<PairingConfirmation, PairingError> {
        if self.state != PairingState::AwaitingHello {
            return Err(PairingError::InvalidState);
        }
        if response.claim_id != self.claim_id {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }
        if response.host_id != self.host_id {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }
        if response.phase != PairingPhase::Hello as i32 {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }
        // WIRE carries the application protocol version on PairingClaimResponse
        // too and treats a zero/absent version as an old peer that must
        // upgrade. Reject it before the authenticated reply is processed.
        if response.protocol_version != PROTOCOL_VERSION {
            self.state = PairingState::Failed;
            return Err(PairingError::ProtocolIncompatible);
        }
        if response.handshake_message.is_empty() {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }

        let session = self.session.take().ok_or(PairingError::InvalidState)?;
        let authenticated = match session.receive(&response.handshake_message) {
            Ok(authenticated) => authenticated,
            Err(error) => {
                self.state = PairingState::Failed;
                return Err(error.into());
            }
        };
        let Some(reply) = PairingHelloReply::decode_payload(authenticated.payload()) else {
            self.state = PairingState::Failed;
            return Err(PairingError::Handshake);
        };
        if reply.protocol_version != PROTOCOL_VERSION {
            self.state = PairingState::Failed;
            return Err(PairingError::ProtocolIncompatible);
        }
        if reply.host_id != self.host_id {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }
        if reply.device_id != self.device_id {
            self.state = PairingState::Failed;
            return Err(PairingError::ResponseMismatch);
        }

        // Only the authenticated transcript supplies the peer identity.
        let fingerprint = authenticated.peer().fingerprint();
        self.authenticated = Some(authenticated);
        self.fingerprint = Some(fingerprint.clone());
        self.state = PairingState::AwaitingConfirmation;

        Ok(PairingConfirmation {
            host_id: self.host_id.clone(),
            access_url: self.access_url.clone(),
            fingerprint_display: format_fingerprint(&fingerprint),
            fingerprint,
        })
    }

    /// Apply the user decision. A rejection or a fingerprint mismatch never
    /// produces msg3.
    pub fn confirm(&mut self, decision: &PairingDecision) -> Result<(), PairingError> {
        if self.state != PairingState::AwaitingConfirmation {
            return Err(PairingError::InvalidState);
        }
        if !decision.approve {
            self.state = PairingState::Cancelled;
            return Err(PairingError::Cancelled);
        }
        if let Some(expected) = &decision.expected_fingerprint {
            let expected = normalize_fingerprint(expected);
            if expected != self.fingerprint.clone().unwrap_or_default() {
                self.state = PairingState::Failed;
                return Err(PairingError::FingerprintMismatch);
            }
        }
        self.state = PairingState::Confirmed;
        Ok(())
    }

    /// Produce the FINISH claim. Only legal after a successful confirmation.
    pub fn write_finish(&mut self) -> Result<PairingClaimRequest, PairingError> {
        if self.state != PairingState::Confirmed {
            return Err(PairingError::InvalidState);
        }
        let host_fingerprint = self.fingerprint.clone().ok_or(PairingError::InvalidState)?;
        let finish = PairingFinish {
            device_id: self.device_id.clone(),
            host_id: self.host_id.clone(),
            host_fingerprint,
            device_auth_hash: crate::util::sha256(self.device_token.as_bytes()).to_vec(),
        };
        let authenticated = self
            .authenticated
            .take()
            .ok_or(PairingError::InvalidState)?;
        let (_, handshake_message) = authenticated.finish(
            &finish.host_fingerprint,
            &self.identity,
            &finish.encode_to_vec(),
        )?;
        self.state = PairingState::AwaitingFinish;
        Ok(PairingClaimRequest {
            token: self.token.clone(),
            claim_id: self.claim_id.clone(),
            phase: PairingPhase::Finish as i32,
            handshake_message,
            device_id: self.device_id.clone(),
            protocol_version: self.protocol_version,
            confirmed: true,
            device_token: self.device_token.clone(),
        })
    }

    /// Consume the FINISH response and return the one-time device token.
    pub fn complete(
        &mut self,
        response: &PairingClaimResponse,
    ) -> Result<PairingCompletion, PairingError> {
        if self.state != PairingState::AwaitingFinish {
            return Err(PairingError::InvalidState);
        }
        let grant_id = validate_finish_reply(
            response,
            &self.claim_id,
            &self.host_id,
            &self.device_id,
            &self.public_key,
            &self.device_token,
        )
        .map_err(FinishRejection::pairing_error)?;
        let device_token = response.device_token.clone();
        self.state = PairingState::Complete;
        Ok(PairingCompletion {
            host_id: self.host_id.clone(),
            device_id: self.device_id.clone(),
            host_fingerprint: self.fingerprint.clone().unwrap_or_default(),
            device_token,
            grant_id,
        })
    }

    /// Abort the flow. No further message can be produced from this state.
    pub fn cancel(&mut self) {
        if !matches!(
            self.state,
            PairingState::Complete | PairingState::Cancelled | PairingState::Failed
        ) {
            self.state = PairingState::Cancelled;
        }
    }
}

trait DecodePayload: Sized {
    fn decode_payload(bytes: &[u8]) -> Option<Self>;
}

impl DecodePayload for PairingHelloReply {
    fn decode_payload(bytes: &[u8]) -> Option<Self> {
        Self::decode(bytes).ok()
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::security::{fingerprint, pairing_prologue, HandshakeSession};

    const ACCESS: &str = "https://access.example.test";
    const TOKEN: &str = "one-time-token";

    fn uri() -> PairingUri {
        parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}",
            urlencoding(ACCESS)
        ))
        .unwrap()
    }

    fn urlencoding(value: &str) -> String {
        url::form_urlencoded::byte_serialize(value.as_bytes()).collect()
    }

    struct TestHost {
        session: HandshakeSession,
        identity: StaticIdentity,
    }

    impl TestHost {
        fn new(uri: &PairingUri, claim_id: &str) -> Self {
            let identity = StaticIdentity::generate();
            let prologue = pairing_prologue(&uri.host_id, &uri.token_hash_hex, claim_id);
            Self {
                session: HandshakeSession::responder(&identity, &prologue).unwrap(),
                identity,
            }
        }

        fn read_hello(&mut self, request: &PairingClaimRequest) -> PairingHello {
            let payload = self.session.read(&request.handshake_message).unwrap();
            PairingHello::decode_payload(&payload).unwrap()
        }

        fn hello_response(
            &mut self,
            request: &PairingClaimRequest,
            lie_about_fingerprint: bool,
        ) -> PairingClaimResponse {
            let hello = self.read_hello(request);
            assert_eq!(hello.device_id, request.device_id);
            let reply = PairingHelloReply {
                host_id: "host-1".into(),
                device_id: request.device_id.clone(),
                protocol_version: PROTOCOL_VERSION,
                capabilities: Some(default_capabilities()),
                host_nonce: random_id(8),
            };
            let handshake_message = self.session.write(&reply.encode_to_vec()).unwrap();
            let real = fingerprint(self.identity.public_key()).expect("fixture Host key");
            PairingClaimResponse {
                claim_id: request.claim_id.clone(),
                host_id: "host-1".into(),
                phase: PairingPhase::Hello as i32,
                handshake_message,
                host_public_key: self.identity.public_key()[..32].to_vec(),
                host_pq_public_key: self.identity.public_key()[32..].to_vec(),
                host_fingerprint: if lie_about_fingerprint {
                    "00".repeat(32)
                } else {
                    real
                },
                device_id: request.device_id.clone(),
                protocol_version: PROTOCOL_VERSION,
                ..Default::default()
            }
        }

        fn finish_response(&mut self, request: &PairingClaimRequest) -> PairingClaimResponse {
            let payload = self.session.read(&request.handshake_message).unwrap();
            let finish = PairingFinish::decode_payload(&payload).unwrap();
            assert_eq!(finish.device_id, request.device_id);
            assert_eq!(finish.host_id, "host-1");
            assert_eq!(
                finish.host_fingerprint,
                fingerprint(self.identity.public_key()).expect("fixture Host key"),
                "FINISH must carry the authenticated Host fingerprint"
            );
            assert_eq!(
                finish.device_auth_hash,
                crate::util::sha256(request.device_token.as_bytes()).to_vec(),
                "FINISH must carry SHA-256(UTF-8(device_token))"
            );
            PairingClaimResponse {
                claim_id: request.claim_id.clone(),
                host_id: "host-1".into(),
                phase: PairingPhase::Finish as i32,
                device_id: request.device_id.clone(),
                device_public_key: self.session.remote_static().unwrap()[..32].to_vec(),
                device_pq_public_key: self.session.remote_static().unwrap()[32..].to_vec(),
                grant_id: "fixture-grant".into(),
                device_token: request.device_token.clone(),
                protocol_version: PROTOCOL_VERSION,
                ..Default::default()
            }
        }
    }

    trait DecodeAny: Sized {
        fn decode_payload(bytes: &[u8]) -> Option<Self>;
    }

    impl DecodeAny for PairingHello {
        fn decode_payload(bytes: &[u8]) -> Option<Self> {
            Self::decode(bytes).ok()
        }
    }

    impl DecodeAny for PairingFinish {
        fn decode_payload(bytes: &[u8]) -> Option<Self> {
            Self::decode(bytes).ok()
        }
    }

    #[test]
    fn parses_optional_ws_override() {
        let encoded = urlencoding(ACCESS);
        let parsed = parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={encoded}&host=host-1&token=t&ws=wss%3A%2F%2Faccess.example.test%2Fv1%2Fws"
        ))
        .unwrap();
        assert_eq!(
            parsed.ws_url.as_deref(),
            Some("wss://access.example.test/v1/ws")
        );
        // Cross-authority ws= overrides are rejected so credentials cannot be redirected.
        assert!(parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={encoded}&host=host-1&token=t&ws=wss%3A%2F%2Faccess.test%2Fv1%2Fws"
        ))
        .is_err());
        let parsed = parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={encoded}&host=host-1&token=t&ws=http%3A%2F%2Faccess.example.test"
        ));
        assert!(parsed.is_err());
        // A path-bearing public URL is coherent only with an explicit WS endpoint.
        let parsed = parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={}&host=host-1&token=t&ws=wss%3A%2F%2Faccess.example.test%2Fv1%2Fws",
            urlencoding("https://access.example.test/base")
        ))
        .unwrap();
        assert_eq!(parsed.access_url.path(), "/base");
    }

    #[test]
    fn parses_valid_uri_without_leaking_token_in_debug() {
        let parsed = uri();
        assert_eq!(parsed.host_id, "host-1");
        assert_eq!(parsed.access_url.as_str(), "https://access.example.test/");
        assert_eq!(parsed.token_hash_hex, sha256_hex(TOKEN.as_bytes()));
        assert_eq!(parsed.expected_fingerprint, None);
        let debug = format!("{parsed:?}");
        assert!(!debug.contains(TOKEN));
        assert!(debug.contains("<redacted>"));
    }

    fn with_fp(pin: &str) -> PairingUri {
        parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}&fp={}",
            urlencoding(ACCESS),
            urlencoding(pin)
        ))
        .expect("invitation with an out-of-band pin")
    }

    #[test]
    fn parses_and_normalizes_an_out_of_band_fingerprint() {
        let pin = "ab".repeat(32);
        assert_eq!(
            with_fp(&pin).expected_fingerprint.as_deref(),
            Some(pin.as_str())
        );
        // A grouped, uppercase display value is the same pin.
        let grouped = format_fingerprint(&pin.to_ascii_uppercase());
        assert_eq!(
            with_fp(&grouped).expected_fingerprint.as_deref(),
            Some(pin.as_str())
        );
        // A complete pin never requires a prompt, and an insecure relay never
        // lets a pin replace the manual comparison.
        assert_eq!(with_fp(&pin).auto_confirm_fingerprint(), Some(pin.as_str()));
        assert!(!with_fp(&pin).is_insecure_transport());
        let plaintext = parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}&fp={pin}",
            urlencoding("http://access.example.test")
        ))
        .expect("plaintext invitation");
        assert!(plaintext.is_insecure_transport());
        assert_eq!(plaintext.auto_confirm_fingerprint(), None);
    }

    #[test]
    fn rejects_malformed_or_duplicated_fingerprint_pins() {
        for pin in [
            "abc".to_owned(),
            String::new(),
            "zz".repeat(32),
            "ab".repeat(32) + "c",
            "ab".repeat(31),
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}&fp={}",
                urlencoding(ACCESS),
                urlencoding(&pin)
            );
            assert!(
                parse_pairing_uri(&uri).is_err(),
                "a corrupt pin must fail closed instead of prompting: {pin:?}"
            );
        }
        let duplicated = format!(
            "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}&fp=a&fp=b",
            urlencoding(ACCESS)
        );
        assert!(parse_pairing_uri(&duplicated).is_err());
    }

    #[test]
    fn a_secure_pin_resolves_without_asking_the_shell() {
        let pin = "cd".repeat(32);
        let decision = resolve_pairing_decision(&with_fp(&pin), &prompt(), |_| {
            panic!("a pinned secure invitation must not prompt the shell")
        });
        assert!(decision.approve);
        assert_eq!(decision.expected_fingerprint.as_deref(), Some(pin.as_str()));
    }

    #[test]
    fn an_unpinned_or_plaintext_invitation_still_asks_the_shell() {
        // No pin at all: legacy invitations keep the manual comparison.
        let decision = resolve_pairing_decision(&uri(), &prompt(), |prompt| {
            assert_eq!(prompt.fingerprint, "00".repeat(32));
            PairingDecision::approve()
        });
        assert!(decision.approve);
        assert_eq!(decision.expected_fingerprint, None);

        // A pin delivered over plaintext HTTP could have been rewritten in
        // flight, so it is ignored and the shell still prompts.
        let plaintext = parse_pairing_uri(&format!(
            "whalerein://pair?v=1&access={}&host=host-1&token={TOKEN}&fp={}",
            urlencoding("http://access.example.test"),
            "ef".repeat(32)
        ))
        .expect("plaintext invitation");
        let decision =
            resolve_pairing_decision(&plaintext, &prompt(), |_| PairingDecision::approve());
        assert!(decision.approve);
        assert_eq!(decision.expected_fingerprint, None);
    }

    fn prompt() -> crate::api::PairingPrompt {
        crate::api::PairingPrompt {
            host_id: "host-1".into(),
            access_url: ACCESS.into(),
            fingerprint: "00".repeat(32),
            fingerprint_display: format_fingerprint(&"00".repeat(32)),
            display_name: "Fixture Hub".into(),
            os_family: "macos".into(),
        }
    }

    #[test]
    fn rejects_invalid_uris() {
        let cases = [
            "",
            "https://pair?v=1&access=x&host=h&token=t",
            "whalerein://other?v=1&access=https%3A%2F%2Fa.test&host=h&token=t",
            "whalerein://pair?access=https%3A%2F%2Fa.test&host=h&token=t",
            "whalerein://pair?v=2&access=https%3A%2F%2Fa.test&host=h&token=t",
            "whalerein://pair?v=1&host=h&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token=",
            "whalerein://pair?v=1&access=ftp%3A%2F%2Fa.test&host=h&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fuser%3Apw%40a.test&host=h&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test%2Fbase&host=h&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token=t&v=1",
            // Host ids are routing/bearer tokens: channel delimiters and ":" are rejected.
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%2Bx&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%23x&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%2Ax&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%2Fx&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=team%3Amac&token=t",
            // Routing ids are URL path segments too: traversal segments and backslashes are rejected.
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=.&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=..&token=t",
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=a%5Cb&token=t",
        ];
        for case in cases {
            assert!(parse_pairing_uri(case).is_err(), "expected reject: {case}");
        }
    }

    #[test]
    fn accepts_dotted_and_path_encoded_punctuation_host_ids() {
        for host in [
            "studio.mac",
            "team?mac",
            "team%20mac",
            "team&mac",
            "team;mac",
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host={}&token=t",
                urlencoding(ACCESS),
                urlencoding(host)
            );
            assert_eq!(
                parse_pairing_uri(&uri).unwrap().host_id,
                host,
                "routable Host id rejected: {host:?}"
            );
        }
    }

    #[test]
    fn rejects_pairing_access_url_with_zero_port() {
        let uri = format!(
            "whalerein://pair?v=1&access={}&host=h&token=t",
            urlencoding("https://access.example.test:0")
        );
        assert!(parse_pairing_uri(&uri).is_err());
    }

    #[test]
    fn cloud_policy_still_rejects_non_loopback_plain_http_origins() {
        // The Cloud persisted-URL rule is unchanged: plaintext is loopback-only.
        // Invitations use the Standalone policy (below); this test pins the
        // shared grammar so a self-hosted allowance can never leak into Cloud.
        for access in [
            "http://access.example.test",
            "http://access.example.test:8080",
            "http://192.168.1.20:8080",
        ] {
            assert!(
                crate::api::config::persisted_access_url(access).is_err(),
                "Cloud policy accepted non-loopback plain-HTTP origin {access:?}"
            );
        }
        for access in [
            "http://127.0.0.1:8080",
            "http://localhost:8080",
            "http://[::1]:8080",
        ] {
            assert!(
                crate::api::config::persisted_access_url(access).is_ok(),
                "Cloud policy rejected loopback HTTP origin {access:?}"
            );
        }
    }

    #[test]
    fn standalone_invitations_accept_plain_http_and_plaintext_websockets() {
        for (access, ws) in [
            (
                "http://access.example.test",
                "wss://access.example.test/v1/ws",
            ),
            (
                "http://access.example.test:8080",
                "wss://access.example.test:8080/v1/ws",
            ),
            ("http://192.168.1.20:8080", "ws://192.168.1.20:8080/v1/ws"),
            (
                "http://192.168.1.20:8080/base",
                "ws://192.168.1.20:8080/v1/ws",
            ),
            ("http://127.0.0.1:8080", "ws://127.0.0.1:8080/v1/ws"),
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host=h&token=t&ws={}",
                urlencoding(access),
                urlencoding(ws)
            );
            assert!(
                parse_pairing_uri(&uri).is_ok(),
                "Standalone policy rejected {access:?} with ws {ws:?}"
            );
        }
        // The Cloud-origin rule still refuses an unrelated non-loopback
        // plaintext spelling when no self-hosted policy applies.
        assert!(crate::api::config::persisted_access_url("http://192.168.1.20:8080").is_err());
    }

    #[test]
    fn invitation_preflight_reports_origin_flags_without_side_effects() {
        let invitation = |access: &str| {
            format!(
                "whalerein://pair?v=1&access={}&host=host-1&token=t",
                urlencoding(access)
            )
        };
        let preflight =
            invitation_preflight(&invitation("http://192.168.1.20:8080"), None).unwrap();
        assert_eq!(preflight.access_origin, "http://192.168.1.20:8080/");
        assert_eq!(preflight.host_id, "host-1");
        assert!(preflight.is_insecure_http);
        assert!(preflight.is_local_network);
        assert!(preflight.conflicts_with_bound_origin.is_none());

        let secure =
            invitation_preflight(&invitation("https://access.example.test"), None).unwrap();
        assert!(!secure.is_insecure_http);
        assert!(!secure.is_local_network);
        assert!(secure.conflicts_with_bound_origin.is_none());

        // A malformed link is an invitation outcome, never a generic input
        // failure: the shell asks for a fresh QR.
        for malformed in [
            "not a link",
            "whalerein://pair?v=2&access=https%3A%2F%2Fa.test&host=h&token=t",
            "whalerein://pair?v=1&host=h&token=t",
            "whalerein://pair?v=1&access=ftp%3A%2F%2Fa.test&host=h&token=t",
        ] {
            assert!(
                matches!(
                    invitation_preflight(malformed, None),
                    Err(crate::api::CoreError::InvitationInvalid)
                ),
                "did not classify malformed invitation {malformed:?}"
            );
        }
    }

    #[test]
    fn invitation_preflight_names_a_bound_origin_conflict() {
        let invitation = |access: &str| {
            format!(
                "whalerein://pair?v=1&access={}&host=host-1&token=t",
                urlencoding(access)
            )
        };
        let bound = "https://bound.example.test/";
        assert!(
            invitation_preflight(&invitation("https://bound.example.test"), Some(bound))
                .unwrap()
                .conflicts_with_bound_origin
                .is_none()
        );
        let conflict =
            invitation_preflight(&invitation("https://other.example.test"), Some(bound)).unwrap();
        assert_eq!(
            conflict.conflicts_with_bound_origin.as_deref(),
            Some("https://bound.example.test/")
        );
        // Host/port differences are a conflict too, and a plaintext HTTP link is
        // still just a conflict here; `connect_standalone` refuses the
        // same-authority downgrade explicitly.
        for access in [
            "https://bound.example.test:8443",
            "http://bound.example.test",
        ] {
            assert!(invitation_preflight(&invitation(access), Some(bound))
                .unwrap()
                .conflicts_with_bound_origin
                .is_some());
        }
    }

    #[test]
    fn invitation_access_url_matches_the_persisted_length_limit() {
        let ws = urlencoding("wss://access.example.test/v1/ws");
        let prefix = "https://access.example.test/";
        let invitation = |access_url_len: usize| {
            let access = format!("{prefix}{}", "a".repeat(access_url_len - prefix.len()));
            assert_eq!(access.len(), access_url_len);
            format!(
                "whalerein://pair?v=1&access={}&host=h&token=t&ws={ws}",
                urlencoding(&access)
            )
        };
        assert!(
            parse_pairing_uri(&invitation(2048)).is_ok(),
            "the invitation parser rejected an Access URL that persisted configuration accepts"
        );
        assert!(
            parse_pairing_uri(&invitation(2049)).is_err(),
            "the invitation parser accepted an Access URL that persisted configuration rejects"
        );
    }

    #[test]
    fn rejects_ambiguous_access_and_ws_authorities() {
        for access in [
            "https:///access.example.test",
            "https://\\access.example.test",
            "https://\\@evil.example",
            "https://access.example.test\\@evil.example",
            "https://access.example.test\\base",
            "https://\taccess.example.test",
            "https://access.example.test\n",
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host=h&token=t",
                urlencoding(access)
            );
            assert!(
                parse_pairing_uri(&uri).is_err(),
                "accepted ambiguous access URL {access:?}"
            );
        }
        for ws in [
            "wss:///access.example.test/v1/ws",
            "ws://\\@evil.example/v1/ws",
            "wss://access.example.test\\path",
            "HTTP://access.example.test",
            " https://access.example.test",
            "wss://access.example.test/v1/ws\tbad",
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host=h&token=t&ws={}",
                urlencoding(ACCESS),
                urlencoding(ws)
            );
            assert!(
                parse_pairing_uri(&uri).is_err(),
                "accepted ambiguous WebSocket endpoint {ws:?}"
            );
        }
        let uri = format!(
            "whalerein://pair?v=1&access={}&host=h&token=t&ws={}",
            urlencoding(ACCESS),
            urlencoding("wss://access.example.test/v1/ws")
        );
        assert_eq!(
            parse_pairing_uri(&uri).unwrap().ws_url.as_deref(),
            Some("wss://access.example.test/v1/ws")
        );
    }

    #[test]
    fn invitation_accepts_plaintext_websockets_under_the_standalone_policy() {
        let invitation = |ws: &str| {
            format!(
                "whalerein://pair?v=1&access={}&host=h&token=t&ws={}",
                urlencoding(ACCESS),
                urlencoding(ws)
            )
        };
        // An invitation always names a WebSocket scheme, never an HTTP one.
        for ws in [
            "http://access.example.test:8080",
            "https://access.example.test",
        ] {
            assert!(
                parse_pairing_uri(&invitation(ws)).is_err(),
                "accepted an HTTP spelling as an invitation WebSocket endpoint {ws:?}"
            );
        }
        // A self-hosted LAN deployment may use plaintext WebSocket when its
        // Access origin matches; downgrading https:// to ws:// is rejected.
        for (access, ws) in [
            (
                "https://access.example.test",
                "wss://access.example.test/v1/ws",
            ),
            (
                "http://access.example.test",
                "ws://access.example.test/v1/ws",
            ),
            ("http://192.168.1.20:8080", "ws://192.168.1.20:8080/v1/ws"),
            ("http://127.0.0.1:8080", "ws://127.0.0.1:8080/v1/ws"),
            ("http://127.0.0.2:8080", "ws://127.0.0.2:8080/v1/ws"),
            ("http://127.0.0.3:8080", "ws://127.0.0.3:8080/v1/ws"),
        ] {
            let uri = format!(
                "whalerein://pair?v=1&access={}&host=h&token=t&ws={}",
                urlencoding(access),
                urlencoding(ws)
            );
            assert!(
                parse_pairing_uri(&uri).is_ok(),
                "rejected a valid invitation WebSocket endpoint {ws:?} for {access:?}"
            );
        }
        assert!(
            parse_pairing_uri(&invitation("ws://access.example.test/v1/ws")).is_err(),
            "accepted a ws:// downgrade for an https:// Access origin"
        );
    }

    #[test]
    fn invitation_text_is_trimmed_bounded_and_never_echoed() {
        let base = "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token=abc";
        for wrapped in [
            format!("  {base}\n"),
            format!("\u{feff}{base}\u{feff}"),
            format!("\n\t{base} \r\n"),
        ] {
            let parsed = parse_pairing_uri(&wrapped).expect("surrounding whitespace is tolerated");
            assert_eq!(parsed.host_id, "h");
            assert_eq!(parsed.token, "abc");
        }

        let host = "h".repeat(whalerein_proto::IdKind::Host.max_bytes() + 1);
        let token = "a".repeat(MAX_PAIRING_TOKEN_BYTES + 1);
        let cases = [
            format!("whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host={host}&token=abc"),
            format!("whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token={token}"),
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%20x&token=abc".to_string(),
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token=ab%20c".to_string(),
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h%7Cx&token=abc".to_string(),
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token=abc%00".to_string(),
            format!(
                "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token={}",
                "a".repeat(MAX_PAIRING_URI_BYTES)
            ),
        ];
        for case in cases {
            assert!(parse_pairing_uri(&case).is_err(), "expected reject");
        }

        let secret = "TOP-SECRET-TOKEN";
        let duplicated = format!(
            "whalerein://pair?v=1&access=https%3A%2F%2Fa.test&host=h&token={secret}&token={secret}"
        );
        let error = parse_pairing_uri(&duplicated).unwrap_err();
        assert!(!format!("{error:?} {error}").contains(secret));
    }

    #[test]
    fn full_pairing_flow_uses_authenticated_hybrid_fingerprint() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        assert_eq!(client.state(), PairingState::AwaitingHello);

        let mut host = TestHost::new(&uri, client.claim_id());
        let response = host.hello_response(&hello, true);
        let confirmation = client.accept_hello(&response).unwrap();
        assert_eq!(client.state(), PairingState::AwaitingConfirmation);
        assert_eq!(
            confirmation.fingerprint,
            fingerprint(host.identity.public_key()).expect("fixture Host key")
        );
        assert_eq!(
            confirmation.fingerprint_display,
            format_fingerprint(&fingerprint(host.identity.public_key()).expect("fixture Host key"),)
        );
        assert_eq!(confirmation.host_id, "host-1");

        client.confirm(&PairingDecision::approve()).unwrap();
        let finish = client.write_finish().unwrap();
        assert!(finish.confirmed);
        assert_eq!(finish.phase, PairingPhase::Finish as i32);
        assert_eq!(client.state(), PairingState::AwaitingFinish);

        let response = host.finish_response(&finish);
        let completion = client.complete(&response).unwrap();
        assert_eq!(completion.device_token, finish.device_token);
        assert_eq!(completion.device_id, "device-1");
        assert_eq!(client.state(), PairingState::Complete);
        assert!(!format!("{completion:?}").contains("device-token"));
    }

    #[test]
    fn write_finish_binds_the_authenticated_host_fingerprint_and_credential_hash() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        // Access may report any fingerprint; only the authenticated transcript
        // supplies the value bound into FINISH.
        let response = host.hello_response(&hello, true);
        let confirmation = client.accept_hello(&response).unwrap();
        let authenticated = fingerprint(host.identity.public_key()).expect("fixture Host key");
        assert_eq!(confirmation.fingerprint, authenticated);
        assert_ne!(response.host_fingerprint, authenticated);
        client.confirm(&PairingDecision::approve()).unwrap();
        let finish_request = client.write_finish().unwrap();
        assert!(!finish_request.device_token.is_empty());
        let payload = host
            .session
            .read(&finish_request.handshake_message)
            .unwrap();
        let finish = PairingFinish::decode_payload(&payload).unwrap();
        assert_eq!(finish.device_id, "device-1");
        assert_eq!(finish.host_id, uri.host_id);
        assert_eq!(finish.host_fingerprint, authenticated);
        assert_eq!(
            finish.device_auth_hash,
            crate::util::sha256(finish_request.device_token.as_bytes()).to_vec(),
            "FINISH must carry SHA-256(UTF-8(device_token))"
        );
    }

    #[test]
    fn rejection_sends_no_msg3() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let response = host.hello_response(&hello, false);
        client.accept_hello(&response).unwrap();

        assert!(matches!(
            client.confirm(&PairingDecision::reject()),
            Err(PairingError::Cancelled)
        ));
        assert_eq!(client.state(), PairingState::Cancelled);
        assert!(matches!(
            client.write_finish(),
            Err(PairingError::InvalidState)
        ));
        assert!(!host.session.is_finished());
    }

    #[test]
    fn fingerprint_mismatch_sends_no_msg3() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let response = host.hello_response(&hello, false);
        client.accept_hello(&response).unwrap();

        assert!(matches!(
            client.confirm(&PairingDecision::expect("00".repeat(32))),
            Err(PairingError::FingerprintMismatch)
        ));
        assert_eq!(client.state(), PairingState::Failed);
        assert!(client.write_finish().is_err());
        assert!(!host.session.is_finished());
    }

    #[test]
    fn expected_fingerprint_accepts_grouped_display() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let response = host.hello_response(&hello, false);
        let confirmation = client.accept_hello(&response).unwrap();
        client
            .confirm(&PairingDecision::expect(
                confirmation.fingerprint_display.clone(),
            ))
            .unwrap();
    }

    #[test]
    fn protocol_version_mismatch_is_rejected_before_confirmation() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let payload = host.session.read(&hello.handshake_message).unwrap();
        let _hello = PairingHello::decode_payload(&payload).unwrap();
        let reply = PairingHelloReply {
            host_id: "host-1".into(),
            device_id: hello.device_id.clone(),
            protocol_version: 99,
            capabilities: Some(default_capabilities()),
            host_nonce: "n".into(),
        };
        let handshake_message = host.session.write(&reply.encode_to_vec()).unwrap();
        let response = PairingClaimResponse {
            claim_id: hello.claim_id.clone(),
            host_id: "host-1".into(),
            phase: PairingPhase::Hello as i32,
            handshake_message,
            protocol_version: 99,
            ..Default::default()
        };
        assert!(matches!(
            client.accept_hello(&response),
            Err(PairingError::ProtocolIncompatible)
        ));
        assert_eq!(client.state(), PairingState::Failed);
        assert!(client.write_finish().is_err());
    }

    #[test]
    fn accept_hello_rejects_protocol_version_mismatches_in_either_field() {
        for (outer, inner) in [
            (0, PROTOCOL_VERSION),
            (PROTOCOL_VERSION + 1, PROTOCOL_VERSION),
            (PROTOCOL_VERSION, 0),
            (PROTOCOL_VERSION, PROTOCOL_VERSION + 1),
        ] {
            let uri = uri();
            let identity = StaticIdentity::generate();
            let (mut client, hello) =
                PairingInitiator::start(&uri, "device-1", &identity, default_capabilities())
                    .unwrap();
            let mut host = TestHost::new(&uri, client.claim_id());
            let payload = host.session.read(&hello.handshake_message).unwrap();
            let _hello = PairingHello::decode_payload(&payload).unwrap();
            let reply = PairingHelloReply {
                host_id: "host-1".into(),
                device_id: hello.device_id.clone(),
                protocol_version: inner,
                capabilities: Some(default_capabilities()),
                host_nonce: "n".into(),
            };
            let handshake_message = host.session.write(&reply.encode_to_vec()).unwrap();
            let response = PairingClaimResponse {
                claim_id: hello.claim_id.clone(),
                host_id: "host-1".into(),
                phase: PairingPhase::Hello as i32,
                handshake_message,
                protocol_version: outer,
                ..Default::default()
            };
            assert!(
                matches!(
                    client.accept_hello(&response),
                    Err(PairingError::ProtocolIncompatible)
                ),
                "outer protocol_version {outer}, authenticated protocol_version {inner}"
            );
            assert_eq!(client.state(), PairingState::Failed);
            assert!(client.write_finish().is_err());
        }
    }

    #[test]
    fn response_mismatches_are_rejected() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, _hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut response = PairingClaimResponse {
            claim_id: "other".into(),
            ..Default::default()
        };
        assert!(matches!(
            client.accept_hello(&response),
            Err(PairingError::ResponseMismatch)
        ));

        let (mut client, _hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        response = PairingClaimResponse {
            claim_id: client.claim_id().into(),
            host_id: "other".into(),
            ..Default::default()
        };
        assert!(matches!(
            client.accept_hello(&response),
            Err(PairingError::ResponseMismatch)
        ));

        let (mut client, _hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        response = PairingClaimResponse {
            claim_id: client.claim_id().into(),
            host_id: "host-1".into(),
            phase: PairingPhase::Finish as i32,
            ..Default::default()
        };
        assert!(matches!(
            client.accept_hello(&response),
            Err(PairingError::ResponseMismatch)
        ));
    }

    #[test]
    fn out_of_order_calls_are_rejected() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, _hello) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        assert!(matches!(
            client.write_finish(),
            Err(PairingError::InvalidState)
        ));
        assert!(matches!(
            client.confirm(&PairingDecision::approve()),
            Err(PairingError::InvalidState)
        ));
        assert!(matches!(
            client.complete(&Default::default()),
            Err(PairingError::InvalidState)
        ));
        client.cancel();
        assert_eq!(client.state(), PairingState::Cancelled);
        client.cancel();
        assert_eq!(client.state(), PairingState::Cancelled);
    }

    fn flow_until_finish(uri: &PairingUri) -> (PairingInitiator, TestHost, PairingClaimRequest) {
        let identity = StaticIdentity::generate();
        let (mut client, hello) =
            PairingInitiator::start(uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(uri, client.claim_id());
        let response = host.hello_response(&hello, false);
        client.accept_hello(&response).unwrap();
        client.confirm(&PairingDecision::approve()).unwrap();
        let finish = client.write_finish().unwrap();
        (client, host, finish)
    }

    #[test]
    fn completion_carries_the_exact_host_owned_grant_identity() {
        let uri = uri();
        let (mut client, mut host, finish) = flow_until_finish(&uri);
        let mut response = host.finish_response(&finish);
        response.grant_id = "grant_01HZX:alpha-1".into();
        let completion = client.complete(&response).unwrap();
        assert_eq!(completion.grant_id, "grant_01HZX:alpha-1");
        assert_eq!(client.state(), PairingState::Complete);
        // The opaque identifier stays out of the Debug rendering.
        let debug = format!("{completion:?}");
        assert!(!debug.contains("grant_01HZX"));
        assert!(debug.contains("<opaque>"));
    }

    #[test]
    fn shared_finish_validation_rejects_every_binding_mismatch() {
        let key = [7_u8; whalerein_crypto::HYBRID_PUBLIC_KEY_LEN];
        let base = PairingClaimResponse {
            claim_id: "claim-1".into(),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            phase: PairingPhase::Finish as i32,
            protocol_version: PROTOCOL_VERSION,
            device_public_key: key[..32].to_vec(),
            device_pq_public_key: key[32..].to_vec(),
            device_token: "token-1".into(),
            grant_id: "grant_1".into(),
            ..Default::default()
        };
        let validate = |response: &PairingClaimResponse| {
            validate_finish_reply(response, "claim-1", "host-1", "device-1", &key, "token-1")
        };
        assert_eq!(validate(&base).unwrap(), "grant_1");

        let mut wrong = base.clone();
        wrong.claim_id = "claim-2".into();
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Claim);
        let mut wrong = base.clone();
        wrong.host_id = "host-2".into();
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Host);
        let mut wrong = base.clone();
        wrong.device_id = "device-2".into();
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Device);
        let mut wrong = base.clone();
        wrong.phase = PairingPhase::Hello as i32;
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Phase);
        let mut wrong = base.clone();
        wrong.protocol_version = 0;
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Protocol);
        let mut wrong = base.clone();
        wrong.device_public_key = vec![9_u8; 32];
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::DeviceKey);
        let mut wrong = base.clone();
        wrong.device_token = "token-2".into();
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::Token);
        let mut wrong = base.clone();
        wrong.grant_id = "not a grant".into();
        assert_eq!(validate(&wrong).unwrap_err(), FinishRejection::GrantId);
        assert_eq!(
            FinishRejection::GrantId.pairing_error(),
            PairingError::InvalidGrantId
        );
        assert_eq!(
            FinishRejection::Protocol.pairing_error(),
            PairingError::ProtocolIncompatible
        );
        assert_eq!(
            FinishRejection::DeviceKey.pairing_error(),
            PairingError::DeviceKeyMismatch
        );
        assert_eq!(
            FinishRejection::Claim.pairing_error(),
            PairingError::ResponseMismatch
        );
    }

    #[test]
    fn completion_rejects_an_empty_grant_identity() {
        let uri = uri();
        let (mut client, mut host, finish) = flow_until_finish(&uri);
        let mut response = host.finish_response(&finish);
        response.grant_id.clear();
        assert!(matches!(
            client.complete(&response),
            Err(PairingError::InvalidGrantId)
        ));
    }

    #[test]
    fn completion_rejects_an_invalid_host_grant_identity() {
        for invalid in [
            "a".repeat(MAX_HOST_GRANT_ID_BYTES + 1),
            "has space".into(),
            "has\nnewline".into(),
            "has|separator".into(),
            "has/slash".into(),
            "has+wildcard".into(),
            "has#wildcard".into(),
            "鲸".into(),
        ] {
            let uri = uri();
            let (mut client, mut host, finish) = flow_until_finish(&uri);
            let mut response = host.finish_response(&finish);
            response.grant_id = invalid.clone();
            let error = client.complete(&response).unwrap_err();
            assert!(
                matches!(error, PairingError::InvalidGrantId),
                "expected InvalidGrantId for {invalid:?}"
            );
            assert!(!format!("{error} {error:?}").contains(&invalid));
        }
    }

    #[test]
    fn valid_grant_identity_is_bounded_and_token_safe() {
        assert!(!is_valid_host_grant_id(""));
        assert!(is_valid_host_grant_id("grant_01HZX:alpha-1.beta"));
        assert!(is_valid_host_grant_id(&"a".repeat(MAX_HOST_GRANT_ID_BYTES)));
        assert!(!is_valid_host_grant_id(
            &"a".repeat(MAX_HOST_GRANT_ID_BYTES + 1)
        ));
        assert!(!is_valid_host_grant_id("grant id"));
    }

    #[test]
    fn completion_rejects_wrong_device_key() {
        let uri = uri();
        let (mut client, mut host, finish) = flow_until_finish(&uri);
        let mut wrong_key = host.finish_response(&finish);
        wrong_key.device_public_key = vec![1; 32];
        assert!(matches!(
            client.complete(&wrong_key),
            Err(PairingError::DeviceKeyMismatch)
        ));
    }

    #[test]
    fn completion_rejects_an_absent_protocol_version() {
        let uri = uri();
        let (mut client, mut host, finish) = flow_until_finish(&uri);
        let mut response = host.finish_response(&finish);
        response.protocol_version = 0;
        assert!(matches!(
            client.complete(&response),
            Err(PairingError::ProtocolIncompatible)
        ));
        assert_eq!(client.state(), PairingState::AwaitingFinish);
    }

    #[test]
    fn completion_rejects_missing_token() {
        let uri = uri();
        let (mut client, mut host, finish) = flow_until_finish(&uri);
        let mut missing_token = host.finish_response(&finish);
        missing_token.device_token.clear();
        assert!(matches!(
            client.complete(&missing_token),
            Err(PairingError::ResponseMismatch)
        ));
    }

    #[test]
    fn start_named_sanitizes_the_display_name() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (client, request) = PairingInitiator::start_named(
            &uri,
            "device-1",
            &identity,
            default_capabilities(),
            "  办公室的笔记本\n",
        )
        .unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        assert_eq!(host.read_hello(&request).display_name, "办公室的笔记本");

        let identity = StaticIdentity::generate();
        let (client, request) = PairingInitiator::start_named(
            &uri,
            "device-1",
            &identity,
            default_capabilities(),
            "x".repeat(80),
        )
        .unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let hello = host.read_hello(&request);
        assert_eq!(hello.display_name.chars().count(), 64);
        assert!(hello.display_name.chars().all(|ch| ch == 'x'));

        assert_eq!(sanitize_display_name(&"鲸".repeat(80)), "鲸".repeat(64));
        assert_eq!(sanitize_display_name(&"鲸".repeat(64)), "鲸".repeat(64));
        assert_eq!(sanitize_display_name("a\u{0001}b"), "ab");
        assert_eq!(sanitize_display_name(" \n\u{007F} "), "");

        let identity = StaticIdentity::generate();
        let (client, request) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let mut host = TestHost::new(&uri, client.claim_id());
        let hello = host.read_hello(&request);
        assert_eq!(hello.display_name, "");
        assert_eq!(hello.os, sanitize_os(std::env::consts::OS));
        assert_eq!(sanitize_os(" macOS "), "macos");
        assert_eq!(sanitize_os("browser"), "");
    }

    #[test]
    fn default_capabilities_cover_first_version_features() {
        let capabilities = default_capabilities();
        assert_eq!(capabilities.protocol_version, PROTOCOL_VERSION);
        let mut actual = capabilities.capabilities;
        actual.sort_unstable();
        let mut expected = vec![
            Capability::Sessions as i32,
            Capability::Events as i32,
            Capability::Messages as i32,
            Capability::Approvals as i32,
            Capability::Interrupt as i32,
            Capability::Sync as i32,
            Capability::Snapshot as i32,
        ];
        expected.sort_unstable();
        assert_eq!(actual, expected);
    }

    #[test]
    fn accept_hello_transitions_to_failed_on_handshake_error_and_complete_checks_phase() {
        let uri = uri();
        let identity = StaticIdentity::generate();
        let (mut client, _request) =
            PairingInitiator::start(&uri, "device-1", &identity, default_capabilities()).unwrap();
        let bad_hello = PairingClaimResponse {
            claim_id: client.claim_id().to_owned(),
            host_id: uri.host_id.clone(),
            phase: PairingPhase::Hello as i32,
            handshake_message: vec![0xDE, 0xAD, 0xBE, 0xEF],
            protocol_version: PROTOCOL_VERSION,
            ..Default::default()
        };
        assert!(matches!(
            client.accept_hello(&bad_hello),
            Err(PairingError::Handshake)
        ));
        assert_eq!(
            client.state(),
            PairingState::Failed,
            "accept_hello must transition to Failed on Noise handshake failure"
        );

        // Separately, complete() must reject phases other than Finish/Status
        // while accepting Status responses from standalone approval polling.
        let (mut client2, mut host, finish_req) = flow_until_finish(&uri);
        let mut response = host.finish_response(&finish_req);
        response.phase = PairingPhase::Hello as i32;
        assert!(
            matches!(
                client2.complete(&response),
                Err(PairingError::ResponseMismatch)
            ),
            "complete() must reject non-Finish/Status phase"
        );
        response.phase = PairingPhase::Status as i32;
        assert!(
            client2.complete(&response).is_ok(),
            "complete() must accept Status phase from standalone approval polling"
        );
    }
}
