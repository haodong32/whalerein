//! Shared Cloud account definitions used by Core and the desktop app.
//!
//! The crate owns the parts both clients must agree on: the baked environment
//! catalogue, the account/session wire types, session-id and expiry
//! validation, and the read-only `me`/session calls. It deliberately does not
//! own tokens, secret storage, the sign-in flows or any UI state; those stay
//! with the client that owns the flow.

pub mod renewal;
pub mod secrets;

use std::time::Duration;

use reqwest::{Client, Method, StatusCode, Url};
use serde::{de::DeserializeOwned, Deserialize, Serialize};
use thiserror::Error;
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
                api_origin: "https://app.whalerein.test",
                issuer: "https://auth.whalerein.test/oidc",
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
        matches!(self, Self::Timeout | Self::Unavailable)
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

/// Reject a session that already expired or has an unusable id.
pub fn validate_session(session_id: &str, expires_at: u64, now: u64) -> Result<(), AccountError> {
    if expires_at <= now || !valid_session_id(session_id) {
        return Err(AccountError::Protocol);
    }
    Ok(())
}

/// Validate the configured Cloud API origin before any request is made.
///
/// The origin is HTTPS except for a loopback HTTP deployment, and it never
/// carries credentials, an explicit port 0, a query or a fragment. This
/// mirrors Core's catalog validator so a configured environment cannot
/// disagree with the shared account client.
pub fn validate_api_origin(api: &Url) -> Result<(), AccountError> {
    let loopback = matches!(
        api.host_str(),
        Some("127.0.0.1" | "localhost" | "::1" | "[::1]")
    );
    let secure = api.scheme() == "https" || (api.scheme() == "http" && loopback);
    if api.cannot_be_a_base()
        || !secure
        || api.port() == Some(0)
        || !api.username().is_empty()
        || api.password().is_some()
        || api.query().is_some()
        || api.fragment().is_some()
    {
        return Err(AccountError::InvalidInput(
            "account API origin must be a secure origin".into(),
        ));
    }
    Ok(())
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
    pub fn new(http: Client, api: Url) -> Result<Self, AccountError> {
        validate_api_origin(&api)?;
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
            Err(AccountError::Protocol)
        ));
        assert!(matches!(
            validate_session("../escape", 10, 5),
            Err(AccountError::Protocol)
        ));
        assert!(!valid_session_id(""));
    }

    #[derive(serde::Deserialize)]
    struct UrlVectors {
        origin: UrlSection,
    }

    #[derive(serde::Deserialize)]
    struct UrlSection {
        accepted: Vec<String>,
        loopback_http: Vec<String>,
        rejected: Vec<String>,
    }

    #[test]
    fn api_origin_vectors_match_the_shared_table() {
        let vectors: UrlVectors =
            serde_json::from_str(include_str!("../../../proto/v1/endpoint_url_vectors.json"))
                .unwrap();
        for value in vectors
            .origin
            .accepted
            .iter()
            .chain(&vectors.origin.loopback_http)
        {
            let url = Url::parse(value)
                .unwrap_or_else(|error| panic!("vector {value:?} does not parse: {error}"));
            assert!(
                validate_api_origin(&url).is_ok(),
                "shared origin vector was rejected: {value:?}"
            );
        }
        for value in &vectors.origin.rejected {
            let result = Url::parse(value)
                .map_err(|_| AccountError::InvalidInput(String::new()))
                .and_then(|url| validate_api_origin(&url));
            assert!(
                matches!(result, Err(AccountError::InvalidInput(_))),
                "shared origin vector was accepted: {value:?}"
            );
        }
    }
}
