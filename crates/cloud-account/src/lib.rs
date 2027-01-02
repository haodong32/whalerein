//! Shared Cloud account definitions used by Core and the desktop app.
//!
//! The crate owns the parts both clients must agree on: the baked environment
//! catalogue, the account/session wire types, session-id and expiry
//! validation, and the read-only `me`/session calls. It deliberately does not
//! own tokens, secret storage, the sign-in flows or any UI state; those stay
//! with the client that owns the flow.

pub mod push;
pub mod renewal;
pub mod secrets;

use std::time::Duration;

use reqwest::{Client, Method, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
use whalerein_endpoint::{EndpointError, LoopbackHttp};
use zeroize::Zeroizing;

/// Largest accepted Cloud response body.
pub const MAX_BODY: usize = 1024 * 1024;

/// Official Cloud environment. Production is the default when unspecified.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "lowercase")]
pub enum CloudEnvironment {
    Local,
    Staging,
    #[default]
    Production,
}

impl CloudEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Local => "local",
            Self::Staging => "staging",
            Self::Production => "production",
        }
    }

    pub fn parse(value: &str) -> Result<Self, String> {
        match value {
            "local" => Ok(Self::Local),
            "staging" => Ok(Self::Staging),
            "production" => Ok(Self::Production),
            other => Err(format!("unknown Cloud environment: {other}")),
        }
    }

    /// Compiled-in origin and service identity for this environment.
    pub fn catalog(self) -> CatalogEntry {
        match self {
            Self::Local => CatalogEntry {
                api_origin: "https://app.local.whalerein.com",
                issuer: "https://auth.local.whalerein.com/oidc",
                service: "official-local",
            },
            Self::Staging => CatalogEntry {
                api_origin: "https://app.staging.whalerein.com",
                issuer: "https://auth.staging.whalerein.com/oidc",
                service: "official-staging",
            },
            Self::Production => CatalogEntry {
                api_origin: "https://app.whalerein.com",
                issuer: "https://login.whalerein.com/oidc",
                service: "official-production",
            },
        }
    }
}

/// One baked catalogue row.
#[derive(Debug, Clone, Copy, PartialEq, Eq)]
pub struct CatalogEntry {
    pub api_origin: &'static str,
    pub issuer: &'static str,
    pub service: &'static str,
}

/// Account identity returned by Central.
#[derive(Clone, Serialize, Deserialize)]
pub struct AccountIdentity {
    pub id: String,
    pub email: String,
    #[serde(default)]
    pub issuer: String,
    #[serde(default)]
    pub subject: String,
}

/// Workspace the account is currently bound to.
#[derive(Clone, Serialize, Deserialize)]
pub struct AccountWorkspace {
    pub id: String,
}

/// Verified account and workspace pair.
#[derive(Clone, Serialize, Deserialize)]
pub struct SignedInAccount {
    pub account: AccountIdentity,
    pub workspace: AccountWorkspace,
}

/// One App session as reported by Central, including the account binding.
#[derive(Clone, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSession {
    pub session_id: String,
    pub expires_at: u64,
    #[serde(flatten)]
    pub account: SignedInAccount,
}

/// One App session as reported by Central.
#[derive(Debug, Serialize, Deserialize)]
#[serde(rename_all = "camelCase")]
pub struct AccountSessionInfo {
    pub session_id: String,
    pub instance_id: String,
    pub expires_at: u64,
    pub state: AccountSessionState,
}

/// Lifecycle state of one App session.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
pub enum AccountSessionState {
    Active,
    Pending,
    Revoked,
}

impl AccountSessionState {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Active => "active",
            Self::Pending => "pending",
            Self::Revoked => "revoked",
        }
    }
}

/// Coarse failure taxonomy shared by every Cloud account call.
#[derive(Debug, Error)]
pub enum AccountError {
    /// Central rejected the credential; the caller must clear it.
    #[error("account credential is no longer accepted")]
    Unauthorized,
    /// The Cloud session already expired; the user should sign in again.
    #[error("account session has expired")]
    SessionExpired,
    /// Cloud does not know the addressed device or session row, or the device
    /// installation was revoked.
    ///
    /// Repeating the request cannot create it: the caller must drop the local
    /// registration instead of retrying.
    #[error("account resource no longer exists")]
    NotFound,
    /// Cloud has not committed this device's client installation row yet
    /// (`404 device_not_found` / `client_not_found`) when servicing a push
    /// registration write (`PUT`).
    ///
    /// Unlike `NotFound` (`device_revoked`), this can occur during a
    /// registration race before pairing finishes, so a registration write
    /// keeps the desired registration pending for retry instead of discarding
    /// it. Push deletes are idempotent: against an absent installation the
    /// same 404 settles as success because the row is already gone.
    #[error("device installation is not registered yet")]
    DeviceNotRegistered,
    /// Central answered with a contract this client cannot use.
    #[error("account service contract is incompatible")]
    Protocol,
    /// The request did not finish in time.
    #[error("account service request timed out")]
    Timeout,
    /// The service could not be reached or answered with an unusable status.
    #[error("account service request failed")]
    Unavailable,
    /// Caller-supplied value is invalid before any request is made.
    #[error("invalid account input: {0}")]
    InvalidInput(String),
}

impl AccountError {
    /// Whether retrying the same call later can succeed.
    pub fn is_retryable(&self) -> bool {
        matches!(
            self,
            Self::Timeout | Self::Unavailable | Self::DeviceNotRegistered
        )
    }
}

/// Validate a Cloud session identifier before it reaches a URL path.
pub fn valid_session_id(value: &str) -> bool {
    !value.is_empty()
        && value.len() <= 128
        && value
            .bytes()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'-' | b'_'))
}

/// Validate a Cloud client (device) identifier before it reaches a URL path.
///
/// Shares the single `proto/v1/WIRE.md` routing-identifier grammar with Core,
/// Access, and Cloud (`whalerein_proto::validate_id`), so a wire-valid Device
/// ID is never rejected locally for length or alphabet reasons.
pub fn valid_device_id(value: &str) -> bool {
    whalerein_proto::validate_id(whalerein_proto::IdKind::Device, value).is_ok()
}

/// Reject a session that already expired or has an unusable id.
pub fn validate_session(session_id: &str, expires_at: u64, now: u64) -> Result<(), AccountError> {
    if !valid_session_id(session_id) {
        return Err(AccountError::Protocol);
    }
    if expires_at <= now {
        return Err(AccountError::SessionExpired);
    }
    Ok(())
}

/// Whether `value` names an explicit authority after `scheme://`.
///
/// Re-exported from the shared endpoint grammar so existing callers keep one
/// import path while the implementation lives in `whalerein-endpoint`.
pub use whalerein_endpoint::has_explicit_authority;

/// Parse and canonicalize a raw Cloud API origin before it reaches a client.
///
/// The raw string must name an explicit authority; hostless and
/// backslash-ambiguous spellings are rejected before the URL parser can
/// normalize them into a different host. Paths are accepted for compatibility
/// with the shared vectors and normalized to the root origin so relative
/// endpoint joins are deterministic. Control characters and whitespace are
/// rejected before parsing.
pub fn parse_api_origin(value: &str) -> Result<Url, AccountError> {
    if value.is_empty() || value.len() > 2048 {
        return Err(AccountError::InvalidInput(
            "account API origin must have an explicit secure authority".into(),
        ));
    }
    whalerein_endpoint::parse_origin(value).map_err(|error| match error {
        EndpointError::MissingScheme
        | EndpointError::MissingAuthority
        | EndpointError::Control
        | EndpointError::Credentials => AccountError::InvalidInput(
            "account API origin must have an explicit secure authority".into(),
        ),
        EndpointError::Invalid | EndpointError::InvalidPort | EndpointError::MissingHost => {
            AccountError::InvalidInput("account API origin is not a valid URL".into())
        }
        _ => AccountError::InvalidInput("account API origin must be a secure origin".into()),
    })
}

/// Validate an already parsed Cloud API origin.
///
/// The origin is HTTPS except for a loopback HTTP deployment, and it never
/// carries credentials, an explicit port 0, a query or a fragment. This
/// delegates to the shared endpoint grammar so a configured environment cannot
/// disagree with Core, the Hub or the desktop Host. Raw configuration strings
/// must be checked with [`parse_api_origin`] (or the shared raw check) first
/// because this function cannot see malformed authority spellings that
/// `Url::parse` already normalized.
pub fn validate_api_origin(api: &Url) -> Result<(), AccountError> {
    whalerein_endpoint::validate_origin_url(api, LoopbackHttp::Aliases).map_err(|_| {
        AccountError::InvalidInput("account API origin must be a secure origin".into())
    })
}

/// Read-only Cloud client for the endpoints both clients share.
///
/// The caller owns TLS, transport options (redirect policy, timeouts) and the
/// credential itself; this type only speaks the wire contract.
#[derive(Clone)]
pub struct AccountApi {
    http: Client,
    api: Url,
}

impl AccountApi {
    /// Construct a client for one validated origin.
    ///
    /// An accepted path origin is reduced to `scheme://host[:port]` so
    /// relative endpoint paths always resolve from the origin root.
    pub fn new(http: Client, api: Url) -> Result<Self, AccountError> {
        validate_api_origin(&api)?;
        let api = whalerein_endpoint::canonical_origin(api);
        Ok(Self { http, api })
    }

    fn endpoint(&self, relative: &str) -> Result<Url, AccountError> {
        self.api
            .join(&format!("api/v1/client/{relative}"))
            .map_err(|_| AccountError::Protocol)
    }

    /// The signed-in account and workspace behind `token`.
    pub async fn me(&self, token: &str) -> Result<AccountSession, AccountError> {
        self.get("me", token).await
    }

    /// All App sessions visible to the account.
    pub async fn sessions(&self, token: &str) -> Result<Vec<AccountSessionInfo>, AccountError> {
        let listing: Sessions = self.get("sessions", token).await?;
        Ok(listing.sessions)
    }

    /// Revoke one App session.
    ///
    /// Revocation is idempotent. Central reports `session_not_found` (404) for
    /// a session row that no longer exists, for example after the retention
    /// sweep removed an expired session a stale listing still showed. The
    /// requested end state already holds then, so the call resolves as
    /// [`AccountSessionState::Revoked`] instead of a retryable service failure;
    /// a retry could never change that answer. A 404 without the documented
    /// problem code stays an unavailable service (wrong base path or a proxy
    /// error page is not a revocation answer).
    pub async fn revoke_session(
        &self,
        token: &str,
        session_id: &str,
    ) -> Result<AccountSessionState, AccountError> {
        if !valid_session_id(session_id) {
            return Err(AccountError::InvalidInput(
                "invalid Cloud session ID".into(),
            ));
        }
        let response = self
            .http
            .post(self.endpoint(&format!("sessions/{session_id}/revoke"))?)
            .bearer_auth(token)
            .send()
            .await
            .map_err(request_error)?;
        if response.status() == StatusCode::NOT_FOUND {
            let code = decode::<Problem>(response)
                .await
                .ok()
                .map(|problem| problem.code);
            if code.as_deref() == Some("session_not_found") {
                return Ok(AccountSessionState::Revoked);
            }
            return Err(AccountError::Unavailable);
        }
        let status: RevocationStatus = decode_scoped(response).await?;
        Ok(status.state)
    }

    async fn get<T: DeserializeOwned>(&self, path: &str, token: &str) -> Result<T, AccountError> {
        let url = self.endpoint(path)?;
        let response = self
            .http
            .request(Method::GET, url)
            .bearer_auth(token)
            .send()
            .await
            .map_err(request_error)?;
        decode_scoped(response).await
    }
}

#[derive(Deserialize)]
struct Sessions {
    sessions: Vec<AccountSessionInfo>,
}

#[derive(Deserialize)]
struct RevocationStatus {
    state: AccountSessionState,
}

async fn decode_scoped<T: DeserializeOwned>(
    response: reqwest::Response,
) -> Result<T, AccountError> {
    if matches!(response.status(), StatusCode::OK | StatusCode::ACCEPTED) {
        return decode(response).await;
    }
    let status = response.status();
    let code = decode::<Problem>(response)
        .await
        .ok()
        .map(|problem| problem.code);
    Err(match code.as_deref() {
        Some("client_upgrade_required") => AccountError::Protocol,
        _ if status == StatusCode::UPGRADE_REQUIRED => AccountError::Protocol,
        _ if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN => {
            AccountError::Unauthorized
        }
        _ if status == StatusCode::REQUEST_TIMEOUT || status == StatusCode::GATEWAY_TIMEOUT => {
            AccountError::Timeout
        }
        _ => AccountError::Unavailable,
    })
}

#[derive(Deserialize)]
struct Problem {
    code: String,
}

async fn decode<T: DeserializeOwned>(mut response: reqwest::Response) -> Result<T, AccountError> {
    let mut body = Zeroizing::new(Vec::new());
    while let Some(chunk) = response.chunk().await.map_err(request_error)? {
        if body.len().saturating_add(chunk.len()) > MAX_BODY {
            return Err(AccountError::Protocol);
        }
        body.extend_from_slice(&chunk);
    }
    serde_json::from_slice(&body).map_err(|_| AccountError::Protocol)
}

fn request_error(error: reqwest::Error) -> AccountError {
    if error.is_timeout() {
        AccountError::Timeout
    } else {
        AccountError::Unavailable
    }
}

/// Default request timeout for shared account calls.
pub const REQUEST_TIMEOUT: Duration = Duration::from_secs(15);

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn catalogue_is_stable_for_each_environment() {
        assert_eq!(CloudEnvironment::Local.catalog().service, "official-local");
        assert_eq!(
            CloudEnvironment::Staging.catalog().issuer,
            "https://auth.staging.whalerein.com/oidc"
        );
        assert_eq!(
            CloudEnvironment::Production.catalog().api_origin,
            "https://app.whalerein.com"
        );
        assert_eq!(CloudEnvironment::default(), CloudEnvironment::Production);
    }

    #[test]
    fn session_validation_rejects_expired_and_malformed() {
        assert!(validate_session("session_1", 10, 5).is_ok());
        assert!(matches!(
            validate_session("session_1", 5, 5),
            Err(AccountError::SessionExpired)
        ));
        assert!(matches!(
            validate_session("../escape", 10, 5),
            Err(AccountError::Protocol)
        ));
        assert!(!valid_session_id(""));
    }

    #[test]
    fn api_origin_parsing_keeps_the_shared_grammar() {
        // The grammar itself is pinned by whalerein-endpoint's vector suite;
        // this asserts the account client's public wrapper and canonical form.
        let base = parse_api_origin("https://app.whalerein.com:8443/base").unwrap();
        assert_eq!(base.as_str(), "https://app.whalerein.com:8443/");
        assert_eq!(
            parse_api_origin("http://localhost:8080").unwrap().as_str(),
            "http://localhost:8080/"
        );
        for rejected in [
            "https:///app.whalerein.com",
            "https://\\app.whalerein.com",
            "https://user@app.whalerein.com",
            "https://app.whalerein.com:0",
            "http://app.whalerein.com",
        ] {
            assert!(
                matches!(
                    parse_api_origin(rejected),
                    Err(AccountError::InvalidInput(_))
                ),
                "accepted invalid origin {rejected:?}"
            );
        }
    }
}
