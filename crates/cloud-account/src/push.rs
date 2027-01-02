//! Device push-token and Live Activity registration routes.
//!
//! These are the §1.4 client routes of the remote APNs contract. Every call
//! uses the retained Cloud App Session bearer and the stored Cloud client id,
//! the body is the camelCase wire shape, and the device/activity tokens are
//! bearer secrets: the request values redact them in `Debug` output and clear
//! them on drop. This module never inspects or logs a token value.

use std::fmt;
use std::time::Duration;

use reqwest::StatusCode;
use serde::Serialize;
use url::Url;
use zeroize::Zeroize;

use crate::{decode, request_error, AccountApi, AccountError, Problem};

/// Timeout applied to one push-registration request.
///
/// The registration is a background projection, never a user-facing read, so it
/// must fail fast and stay retryable instead of holding an app transition open.
pub const PUSH_REQUEST_TIMEOUT: Duration = Duration::from_secs(10);

/// Mobile platform a registration belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PushPlatform {
    Ios,
    Android,
}

impl PushPlatform {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Ios => "ios",
            Self::Android => "android",
        }
    }
}

/// APNs environment the device token is valid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "lowercase")]
pub enum PushEnvironment {
    Sandbox,
    Production,
}

impl PushEnvironment {
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Sandbox => "sandbox",
            Self::Production => "production",
        }
    }
}

/// Per-event notification switches carried with the token.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushPreferences {
    pub alerts_enabled: bool,
    pub approvals_enabled: bool,
    pub completion_enabled: bool,
    pub live_activities_enabled: bool,
}

/// One idempotent push-token upsert.
///
/// `device_token` and `push_to_start_token` are redacted by `Debug` and zeroed
/// on drop, so a tracing field or a panic message cannot disclose them.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct PushRegistration {
    pub platform: PushPlatform,
    pub bundle_id: String,
    pub apns_env: PushEnvironment,
    pub device_token: String,
    pub push_to_start_token: Option<String>,
    pub preferences: PushPreferences,
}

impl fmt::Debug for PushRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("PushRegistration")
            .field("platform", &self.platform)
            .field("bundle_id", &self.bundle_id)
            .field("apns_env", &self.apns_env)
            .field("device_token", &TokenPresence(self.device_token.len()))
            .field(
                "push_to_start_token",
                &self
                    .push_to_start_token
                    .as_deref()
                    .map(|token| TokenPresence(token.len())),
            )
            .field("preferences", &self.preferences)
            .finish()
    }
}

impl PushRegistration {
    /// Validate the values that become part of the URL or that the Cloud route
    /// rejects as malformed before any request is made.
    pub fn validate(&self) -> Result<(), AccountError> {
        if !valid_bundle_id(&self.bundle_id) {
            return Err(AccountError::InvalidInput(
                "bundle id is not a valid reverse-DNS identifier".into(),
            ));
        }
        if !valid_push_token(&self.device_token) {
            return Err(AccountError::InvalidInput(
                "device token is not lowercase hexadecimal".into(),
            ));
        }
        if self
            .push_to_start_token
            .as_deref()
            .is_some_and(|token| !valid_push_token(token))
        {
            return Err(AccountError::InvalidInput(
                "push-to-start token is not lowercase hexadecimal".into(),
            ));
        }
        Ok(())
    }
}

impl Drop for PushRegistration {
    fn drop(&mut self) {
        self.device_token.zeroize();
        if let Some(token) = self.push_to_start_token.as_mut() {
            token.zeroize();
        }
    }
}

/// One single-focus Live Activity binding for a device.
#[derive(Clone, PartialEq, Eq, Serialize)]
#[serde(rename_all = "camelCase")]
pub struct LiveActivityRegistration {
    pub host_id: String,
    pub route_key: String,
    pub activity_token: String,
    pub started_at_unix_ms: i64,
}

impl fmt::Debug for LiveActivityRegistration {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        formatter
            .debug_struct("LiveActivityRegistration")
            .field("host_id", &self.host_id)
            .field("route_key", &self.route_key)
            .field("activity_token", &TokenPresence(self.activity_token.len()))
            .field("started_at_unix_ms", &self.started_at_unix_ms)
            .finish()
    }
}

impl LiveActivityRegistration {
    pub fn validate(&self) -> Result<(), AccountError> {
        if !valid_route_key(&self.route_key) {
            return Err(AccountError::InvalidInput(
                "route key is not 32 lowercase hexadecimal characters".into(),
            ));
        }
        if whalerein_proto::validate_id(whalerein_proto::IdKind::Host, &self.host_id).is_err() {
            return Err(AccountError::InvalidInput(
                "host id is not a valid identifier".into(),
            ));
        }
        if !valid_push_token(&self.activity_token) {
            return Err(AccountError::InvalidInput(
                "activity token is not lowercase hexadecimal".into(),
            ));
        }
        Ok(())
    }
}

impl Drop for LiveActivityRegistration {
    fn drop(&mut self) {
        self.activity_token.zeroize();
    }
}

/// Redacted token summary: only its presence and length are ever formatted.
struct TokenPresence(usize);

impl fmt::Debug for TokenPresence {
    fn fmt(&self, formatter: &mut fmt::Formatter<'_>) -> fmt::Result {
        if self.0 == 0 {
            formatter.write_str("absent")
        } else {
            formatter.write_str("present")
        }
    }
}

/// Whether `value` is a lowercase hexadecimal token accepted by Cloud.
///
/// APNs device tokens and iOS 18 ActivityKit push tokens are at least 32
/// lowercase hexadecimal characters; this matches Cloud's `ValidToken` lower
/// bound so a client never journals and sends a value the server always
/// rejects. The upper bound keeps a malformed client from pushing an unbounded
/// value into the stored row.
pub fn valid_push_token(value: &str) -> bool {
    value.len() >= 32
        && value.len() <= 512
        && value.len() % 2 == 0
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

/// Whether `value` is a generic reverse-DNS bundle identifier accepted by
/// Cloud for non-APNs platforms: 3-200 ASCII bytes, starting alphanumeric and
/// continuing with alphanumerics, `.` or `-`. APNs iOS topics are further
/// restricted by Cloud's deployment whitelist.
pub fn valid_bundle_id(value: &str) -> bool {
    let bytes = value.as_bytes();
    (3..=200).contains(&bytes.len())
        && bytes[0].is_ascii_alphanumeric()
        && bytes[1..]
            .iter()
            .all(|byte| byte.is_ascii_alphanumeric() || matches!(byte, b'.' | b'-'))
}

/// Whether `value` is a 32-character lowercase hexadecimal id.
pub fn valid_route_key(value: &str) -> bool {
    value.len() == 32
        && value
            .bytes()
            .all(|byte| byte.is_ascii_hexdigit() && !byte.is_ascii_uppercase())
}

impl AccountApi {
    /// Idempotently upsert this device's push registration.
    pub async fn put_push_token(
        &self,
        token: &str,
        device_id: &str,
        registration: &PushRegistration,
    ) -> Result<(), AccountError> {
        registration.validate()?;
        let url = self.device_endpoint(device_id, "push-token")?;
        let response = self
            .http
            .put(url)
            .bearer_auth(token)
            .timeout(PUSH_REQUEST_TIMEOUT)
            .json(registration)
            .send()
            .await
            .map_err(request_error)?;
        expect_no_content(response, PushWrite::Upsert).await
    }

    /// Clear the device push registration and any Live Activity binding.
    pub async fn delete_push_token(
        &self,
        token: &str,
        device_id: &str,
    ) -> Result<(), AccountError> {
        let url = self.device_endpoint(device_id, "push-token")?;
        let response = self
            .http
            .delete(url)
            .bearer_auth(token)
            .timeout(PUSH_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(request_error)?;
        expect_no_content(response, PushWrite::Delete).await
    }

    /// Bind the device's single focused Live Activity.
    pub async fn put_live_activity(
        &self,
        token: &str,
        device_id: &str,
        registration: &LiveActivityRegistration,
    ) -> Result<(), AccountError> {
        registration.validate()?;
        let url = self.device_endpoint(device_id, "live-activity")?;
        let response = self
            .http
            .put(url)
            .bearer_auth(token)
            .timeout(PUSH_REQUEST_TIMEOUT)
            .json(registration)
            .send()
            .await
            .map_err(request_error)?;
        expect_no_content(response, PushWrite::Upsert).await
    }

    /// Unbind the device's Live Activity.
    pub async fn delete_live_activity(
        &self,
        token: &str,
        device_id: &str,
    ) -> Result<(), AccountError> {
        let url = self.device_endpoint(device_id, "live-activity")?;
        let response = self
            .http
            .delete(url)
            .bearer_auth(token)
            .timeout(PUSH_REQUEST_TIMEOUT)
            .send()
            .await
            .map_err(request_error)?;
        expect_no_content(response, PushWrite::Delete).await
    }

    fn device_endpoint(&self, device_id: &str, suffix: &str) -> Result<Url, AccountError> {
        if !crate::valid_device_id(device_id) {
            return Err(AccountError::InvalidInput("invalid Cloud client id".into()));
        }
        let encoded = whalerein_endpoint::encoded_endpoint(
            self.api.as_str(),
            &["api", "v1", "devices", device_id, suffix],
        );
        Url::parse(&encoded).map_err(|_| AccountError::Protocol)
    }
}

/// Which push write produced a response.
///
/// Only registration writes (`PUT`) treat an absent installation as a
/// retryable registration race. Deletes are idempotent, so an absent
/// installation already has the intended end state.
#[derive(Clone, Copy, PartialEq, Eq)]
enum PushWrite {
    Upsert,
    Delete,
}

/// Decode the documented `204 No Content` success and map every failure onto
/// the shared account error taxonomy.
async fn expect_no_content(
    response: reqwest::Response,
    write: PushWrite,
) -> Result<(), AccountError> {
    let status = response.status();
    if matches!(
        status,
        StatusCode::OK | StatusCode::NO_CONTENT | StatusCode::ACCEPTED
    ) {
        return Ok(());
    }
    let code = decode::<Problem>(response)
        .await
        .ok()
        .map(|problem| problem.code);
    Err(match code.as_deref() {
        Some("client_upgrade_required") => AccountError::Protocol,
        // Cloud's Host-removal fence (BUG-022) refuses a push write for a Host
        // whose removal is in progress or committed with this problem code.
        // That is a definitive rejection of the push intent, not a dead or
        // unauthorized App session: mapping it to `Unauthorized` would keep
        // the journal pending as an authentication failure and replay the PUT
        // on every foreground/retry while the session is perfectly valid.
        // Bare 403 responses without this code keep the authentication arm.
        Some("host_not_authorized") => AccountError::InvalidInput(
            "the host is not authorized for this push registration".into(),
        ),
        Some("device_revoked") => AccountError::NotFound,
        // `device_not_found` / `client_not_found` can occur when push
        // registration races ahead of pairing committing the client row. Keep
        // that registration write retryable instead of permanently discarding
        // push for this install. A DELETE against the absent row already has
        // its intended end state (mirroring `revoke_session`'s
        // `session_not_found` handling), so it settles as idempotent success
        // and Core clears the pending clearing intent.
        Some("device_not_found" | "client_not_found") => match write {
            PushWrite::Upsert => AccountError::DeviceNotRegistered,
            PushWrite::Delete => return Ok(()),
        },
        _ if status == StatusCode::UPGRADE_REQUIRED => AccountError::Protocol,
        _ if status == StatusCode::UNAUTHORIZED || status == StatusCode::FORBIDDEN => {
            AccountError::Unauthorized
        }
        _ if status == StatusCode::NOT_FOUND || status == StatusCode::GONE => {
            AccountError::NotFound
        }
        _ if matches!(
            status,
            StatusCode::REQUEST_TIMEOUT | StatusCode::GATEWAY_TIMEOUT
        ) =>
        {
            AccountError::Timeout
        }
        _ if status == StatusCode::BAD_REQUEST || status == StatusCode::UNPROCESSABLE_ENTITY => {
            AccountError::InvalidInput("the push registration was rejected".into())
        }
        _ => AccountError::Unavailable,
    })
}
