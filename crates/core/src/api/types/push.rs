//! Device push and Live Activity registration projections.
//!
//! Core persists the desired registration and reconciles it with the Cloud push
//! gateway; these types are the content-free view a shell renders. Tokens never
//! cross this boundary: only their presence and a truncated fingerprint do.

use serde::{Deserialize, Serialize};

/// Mobile platform a registration belongs to.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "ios" => Some(Self::Ios),
            "android" => Some(Self::Android),
            _ => None,
        }
    }
}

/// APNs environment the device token is valid for.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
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

    pub fn parse(value: &str) -> Option<Self> {
        match value {
            "sandbox" => Some(Self::Sandbox),
            "production" => Some(Self::Production),
            _ => None,
        }
    }
}

/// Per-event notification switches carried with the registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushPreferences {
    pub alerts_enabled: bool,
    pub approvals_enabled: bool,
    pub completion_enabled: bool,
    pub live_activities_enabled: bool,
}

/// One desired device registration passed into Core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct PushRegistrationInput {
    pub platform: PushPlatform,
    pub bundle_id: String,
    pub environment: PushEnvironment,
    pub device_token: Option<String>,
    pub push_to_start_token: Option<String>,
    pub preferences: PushPreferences,
}

/// One desired Live Activity binding passed into Core.
///
/// `activity_token: None` unbinds the device's focused activity.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct LiveActivityRegistrationInput {
    pub host_id: String,
    pub route_key: String,
    pub activity_token: Option<String>,
    pub started_at_unix_ms: i64,
}

/// Content-free projection of one persisted registration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushRegistrationProjection {
    pub platform: String,
    pub bundle_id: String,
    pub environment: String,
    pub has_device_token: bool,
    pub has_push_to_start_token: bool,
    /// Truncated SHA-256 of the device token, for support correlation only.
    pub device_token_fingerprint: String,
    pub preferences: PushPreferences,
}

/// Content-free projection of one focused Live Activity binding.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushLiveActivityProjection {
    pub host_id: String,
    pub route_key: String,
    pub has_activity_token: bool,
    pub started_at_unix_ms: i64,
}

/// Everything a shell needs to reflect the remote push projection.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
pub struct PushRegistrationStatus {
    pub registration: Option<PushRegistrationProjection>,
    /// A desired state still awaits a Cloud round trip.
    pub sync_pending: bool,
    /// Content-free failure code of the last failed sync leg.
    pub last_error_code: Option<String>,
    pub live_activity: Option<PushLiveActivityProjection>,
    /// Whether Cloud alert delivery is confirmed for the current session.
    ///
    /// Only the alert-registration leg decides this: a pending or failed Live
    /// Activity binding does not affect alert delivery, so shells must keep
    /// suppressing the local fallback while alert registration is confirmed.
    #[serde(default)]
    pub registration_ready: bool,
}
