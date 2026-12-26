//! Remote push and Live Activity registration projection.
//!
//! Core owns the desired registration, its durable outbox and the Cloud
//! reconciliation. A shell only renders this content-free view: it learns
//! whether a token exists and how it is truncated-fingerprinted, never the token
//! itself.

use serde::{Deserialize, Serialize};

/// Mobile platform a registration belongs to.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PushPlatform {
    #[default]
    Ios,
    Android,
}

impl From<crate::api::PushPlatform> for PushPlatform {
    fn from(value: crate::api::PushPlatform) -> Self {
        match value {
            crate::api::PushPlatform::Ios => Self::Ios,
            crate::api::PushPlatform::Android => Self::Android,
        }
    }
}

impl From<PushPlatform> for crate::api::PushPlatform {
    fn from(value: PushPlatform) -> Self {
        match value {
            PushPlatform::Ios => Self::Ios,
            PushPlatform::Android => Self::Android,
        }
    }
}

/// APNs environment the device token is valid for.
#[derive(Debug, Clone, Copy, Default, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PushEnvironment {
    #[default]
    Sandbox,
    Production,
}

impl From<crate::api::PushEnvironment> for PushEnvironment {
    fn from(value: crate::api::PushEnvironment) -> Self {
        match value {
            crate::api::PushEnvironment::Sandbox => Self::Sandbox,
            crate::api::PushEnvironment::Production => Self::Production,
        }
    }
}

impl From<PushEnvironment> for crate::api::PushEnvironment {
    fn from(value: PushEnvironment) -> Self {
        match value {
            PushEnvironment::Sandbox => Self::Sandbox,
            PushEnvironment::Production => Self::Production,
        }
    }
}

/// Per-event notification switches carried with the registration.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PushPreferences {
    pub alerts_enabled: bool,
    pub approvals_enabled: bool,
    pub completion_enabled: bool,
    pub live_activities_enabled: bool,
}

impl From<crate::api::PushPreferences> for PushPreferences {
    fn from(value: crate::api::PushPreferences) -> Self {
        Self {
            alerts_enabled: value.alerts_enabled,
            approvals_enabled: value.approvals_enabled,
            completion_enabled: value.completion_enabled,
            live_activities_enabled: value.live_activities_enabled,
        }
    }
}

impl From<PushPreferences> for crate::api::PushPreferences {
    fn from(value: PushPreferences) -> Self {
        Self {
            alerts_enabled: value.alerts_enabled,
            approvals_enabled: value.approvals_enabled,
            completion_enabled: value.completion_enabled,
            live_activities_enabled: value.live_activities_enabled,
        }
    }
}

/// Content-free projection of one persisted registration.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PushRegistrationView {
    pub platform: PushPlatform,
    pub bundle_id: String,
    pub environment: PushEnvironment,
    pub has_device_token: bool,
    pub has_push_to_start_token: bool,
    /// Truncated, non-reversible token fingerprint for support correlation.
    pub device_token_fingerprint: String,
    pub preferences: PushPreferences,
}

impl From<crate::api::PushRegistrationProjection> for PushRegistrationView {
    fn from(value: crate::api::PushRegistrationProjection) -> Self {
        Self {
            platform: match value.platform.as_str() {
                "android" => PushPlatform::Android,
                _ => PushPlatform::Ios,
            },
            bundle_id: value.bundle_id,
            environment: match value.environment.as_str() {
                "production" => PushEnvironment::Production,
                _ => PushEnvironment::Sandbox,
            },
            has_device_token: value.has_device_token,
            has_push_to_start_token: value.has_push_to_start_token,
            device_token_fingerprint: value.device_token_fingerprint,
            preferences: value.preferences.into(),
        }
    }
}

/// Content-free projection of one focused Live Activity binding.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PushLiveActivityView {
    pub host_id: String,
    pub route_key: String,
    pub has_activity_token: bool,
    pub started_at_unix_ms: i64,
}

impl From<crate::api::PushLiveActivityProjection> for PushLiveActivityView {
    fn from(value: crate::api::PushLiveActivityProjection) -> Self {
        Self {
            host_id: value.host_id,
            route_key: value.route_key,
            has_activity_token: value.has_activity_token,
            started_at_unix_ms: value.started_at_unix_ms,
        }
    }
}

/// Remote push projection carried on `ShellSnapshot`.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(default)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PushSnapshot {
    pub registration: Option<PushRegistrationView>,
    /// A desired state still awaits a Cloud round trip.
    pub sync_pending: bool,
    /// Content-free failure code of the last sync attempt.
    pub last_error_code: Option<String>,
    pub live_activity: Option<PushLiveActivityView>,
    /// True when Cloud push delivery is confirmed for the current session.
    /// Shells use it to suppress the local fallback notification so the same
    /// alert is never delivered twice. Only the alert-registration leg decides
    /// it; a pending or failed Live Activity leg keeps it true.
    pub registration_ready: bool,
}

impl From<crate::api::PushRegistrationStatus> for PushSnapshot {
    fn from(value: crate::api::PushRegistrationStatus) -> Self {
        let registration_ready = value.registration_ready;
        Self {
            registration: value.registration.map(Into::into),
            sync_pending: value.sync_pending,
            last_error_code: value.last_error_code,
            live_activity: value.live_activity.map(Into::into),
            registration_ready,
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn projection_round_trips_the_registration_without_tokens() {
        let status = crate::api::PushRegistrationStatus {
            registration: Some(crate::api::PushRegistrationProjection {
                platform: "ios".to_owned(),
                bundle_id: "com.whalerein.ios".to_owned(),
                environment: "production".to_owned(),
                has_device_token: true,
                has_push_to_start_token: false,
                device_token_fingerprint: "deadbeef".to_owned(),
                preferences: crate::api::PushPreferences {
                    alerts_enabled: true,
                    approvals_enabled: false,
                    completion_enabled: true,
                    live_activities_enabled: true,
                },
            }),
            sync_pending: false,
            last_error_code: None,
            live_activity: Some(crate::api::PushLiveActivityProjection {
                host_id: "host-1".to_owned(),
                route_key: "a".repeat(32),
                has_activity_token: true,
                started_at_unix_ms: 5,
            }),
            registration_ready: true,
        };
        let snapshot: PushSnapshot = status.into();
        assert!(snapshot.registration_ready);
        let registration = snapshot.registration.expect("registration");
        assert_eq!(registration.platform, PushPlatform::Ios);
        assert_eq!(registration.environment, PushEnvironment::Production);
        assert_eq!(registration.bundle_id, "com.whalerein.ios");
        assert!(registration.has_device_token);
        assert!(!registration.has_push_to_start_token);
        assert_eq!(registration.device_token_fingerprint, "deadbeef");
        assert!(!registration.preferences.approvals_enabled);
        let live = snapshot.live_activity.expect("live activity");
        assert_eq!(live.host_id, "host-1");
        assert!(live.has_activity_token);
    }

    #[test]
    fn conversion_preserves_alert_readiness_independently_of_live_activity_sync() {
        let base = crate::api::PushRegistrationStatus {
            registration: Some(crate::api::PushRegistrationProjection {
                platform: "ios".to_owned(),
                bundle_id: "com.whalerein.ios".to_owned(),
                environment: "sandbox".to_owned(),
                has_device_token: true,
                has_push_to_start_token: false,
                device_token_fingerprint: String::new(),
                preferences: crate::api::PushPreferences::default(),
            }),
            sync_pending: true,
            last_error_code: Some("unavailable".to_owned()),
            live_activity: None,
            registration_ready: true,
        };
        let snapshot: PushSnapshot = base.into();
        assert!(
            snapshot.registration_ready,
            "a pending or failed Live Activity leg must not unset alert readiness"
        );
        assert!(snapshot.sync_pending);
        assert_eq!(snapshot.last_error_code.as_deref(), Some("unavailable"));

        let snapshot: PushSnapshot = crate::api::PushRegistrationStatus {
            registration_ready: false,
            ..crate::api::PushRegistrationStatus::default()
        }
        .into();
        assert!(snapshot.registration.is_none());
        assert!(!snapshot.registration_ready);
        assert!(snapshot.last_error_code.is_none());
    }

    #[test]
    fn platform_and_environment_convert_both_ways() {
        for platform in [PushPlatform::Ios, PushPlatform::Android] {
            let api: crate::api::PushPlatform = platform.into();
            assert_eq!(PushPlatform::from(api), platform);
        }
        for environment in [PushEnvironment::Sandbox, PushEnvironment::Production] {
            let api: crate::api::PushEnvironment = environment.into();
            assert_eq!(PushEnvironment::from(api), environment);
        }
    }
}
