//! Stable, content-free failure codes shared by every platform shell.
//!
//! Cores and Hosts report failures with stable string codes. The projection
//! layer maps them onto one closed enum so Swift, Kotlin and the CLI render the
//! same state instead of re-deriving policy from raw strings. Messages never
//! cross this boundary: only a code and a retryability bit do.

use crate::api::CoreError;
use serde::{Deserialize, Serialize};

/// One cross-platform failure code.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ErrorCode {
    /// A request value failed local validation.
    InvalidInput,
    /// The addressed object does not exist.
    NotFound,
    /// The device is not authorized for the requested object.
    Unauthorized,
    /// Fresh Cloud authentication is required.
    AuthenticationRequired,
    /// Cloud authorization expired.
    AuthorizationExpired,
    /// The device grant was revoked.
    Revoked,
    /// A workspace traffic quota is used up.
    QuotaExhausted,
    /// The workspace has reached its maximum number of active client devices.
    DeviceQuotaExceeded,
    /// Native Host removal requires reviewing the enrollment target in the Cloud console.
    RemovalReviewRequired,
    /// The Host is not reachable.
    HostOffline,
    /// The Host rejected the request.
    HostRejected,
    /// A bounded request timed out.
    Timeout,
    /// A command may or may not have been applied.
    UnknownResult,
    /// Two authoritative facts conflict.
    Conflict,
    /// The peer does not support the requested capability.
    Unsupported,
    /// The peer speaks an incompatible contract version.
    ProtocolIncompatible,
    /// Several source instances are eligible and none was selected.
    SelectionRequired,
    /// The selected source instance is unavailable.
    InstanceUnavailable,
    /// The reviewed approval facts no longer match the live approval.
    ApprovalDigestMismatch,
    /// The operation was cancelled.
    Cancelled,
    /// The client has no committed pairing.
    NotPaired,
    /// The transport channel changed under an in-flight command.
    ChannelMismatch,
    /// The request exceeds a transport budget.
    PayloadTooLarge,
    /// The peer asked the client to slow down.
    RateLimited,
    /// A dependency is temporarily unavailable.
    Unavailable,
    /// An internal invariant failed.
    Internal,
    /// The model catalog changed since the picker loaded it.
    StaleCatalog,
    /// No conversation is open for the requested action.
    NotOpen,
    /// A scenario identifier is unknown to this build.
    UnknownScenario,
    /// The peer presented a TLS certificate this client does not trust.
    TlsUntrusted,
    /// The platform denied local-network access.
    LocalNetworkDenied,
    /// The invitation belongs to a different self-hosted server than the bound one.
    ServerMismatch,
    /// The invitation or enrollment token is past its deadline.
    InvitationExpired,
    /// The invitation or enrollment token is invalid or already used.
    InvitationInvalid,
    /// A bound HTTPS origin would have to become plaintext HTTP.
    InsecureDowngrade,
    /// A failure code this build does not classify.
    Other,
}

impl ErrorCode {
    /// Stable wire token. Kept identical to the Core vocabulary where one
    /// exists so logs and CLI exit paths stay comparable.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::InvalidInput => "invalid_argument",
            Self::NotFound => "not_found",
            Self::Unauthorized => "unauthorized",
            Self::AuthenticationRequired => "authentication_required",
            Self::AuthorizationExpired => "authorization_expired",
            Self::Revoked => "revoked",
            Self::QuotaExhausted => "quota_exhausted",
            Self::DeviceQuotaExceeded => "device_quota_exceeded",
            Self::RemovalReviewRequired => "removal_review_required",
            Self::HostOffline => "host_offline",
            Self::HostRejected => "rejected",
            Self::Timeout => "timeout",
            Self::UnknownResult => "unknown",
            Self::Conflict => "conflict",
            Self::Unsupported => "unsupported_capability",
            Self::ProtocolIncompatible => "protocol_version_incompatible",
            Self::SelectionRequired => "selection_required",
            Self::InstanceUnavailable => "instance_unavailable",
            Self::ApprovalDigestMismatch => "payload_digest_mismatch",
            Self::Cancelled => "cancelled",
            Self::NotPaired => "not_paired",
            Self::ChannelMismatch => "channel_mismatch",
            Self::PayloadTooLarge => "payload_too_large",
            Self::RateLimited => "rate_limited",
            Self::Unavailable => "unavailable",
            Self::Internal => "internal_error",
            Self::StaleCatalog => "stale_catalog",
            Self::NotOpen => "not_open",
            Self::UnknownScenario => "unknown_scenario",
            Self::TlsUntrusted => "tls_untrusted",
            Self::LocalNetworkDenied => "local_network_denied",
            Self::ServerMismatch => "server_mismatch",
            Self::InvitationExpired => "invitation_expired",
            Self::InvitationInvalid => "invitation_invalid",
            Self::InsecureDowngrade => "insecure_downgrade",
            Self::Other => "other",
        }
    }

    /// Whether retrying the same action can succeed without a user change.
    pub fn is_retryable(self) -> bool {
        matches!(
            self,
            Self::HostOffline
                | Self::Timeout
                | Self::UnknownResult
                | Self::Unavailable
                | Self::RateLimited
                | Self::QuotaExhausted
                | Self::ChannelMismatch
                | Self::AuthorizationExpired
        )
    }

    /// Classify one Core or Host stable code.
    pub fn from_wire(code: &str) -> Self {
        match code {
            "error_code_unspecified" => Self::Internal,
            "invalid_argument" => Self::InvalidInput,
            "not_found" => Self::NotFound,
            "unauthorized" => Self::Unauthorized,
            "forbidden" => Self::Unauthorized,
            "authentication_required" => Self::AuthenticationRequired,
            "authorization_expired" => Self::AuthorizationExpired,
            "revoked" => Self::Revoked,
            "quota_exhausted" => Self::QuotaExhausted,
            "device_quota_exceeded" => Self::DeviceQuotaExceeded,
            "removal_review_required" => Self::RemovalReviewRequired,
            "host_offline" | "observation_interrupted" => Self::HostOffline,
            "rejected" => Self::HostRejected,
            "timeout" => Self::Timeout,
            "unknown" => Self::UnknownResult,
            "conflict" => Self::Conflict,
            "expired" => Self::Unavailable,
            "unsupported_capability" => Self::Unsupported,
            "unsupported" => Self::Unsupported,
            "protocol_version_incompatible" => Self::ProtocolIncompatible,
            "approval_expired"
            | "approval_version_mismatch"
            | "approval_already_resolved"
            | "approval_unavailable" => Self::Conflict,
            "snapshot_required" => Self::Unavailable,
            "revocations_pending" => Self::Unavailable,
            "internal" => Self::Internal,
            "selection_required" => Self::SelectionRequired,
            "instance_unavailable" => Self::InstanceUnavailable,
            "payload_digest_mismatch" => Self::ApprovalDigestMismatch,
            "cancelled" => Self::Cancelled,
            "not_paired" => Self::NotPaired,
            "channel_mismatch" => Self::ChannelMismatch,
            "channel_replaced" => Self::Unavailable,
            "route_stale" => Self::Unavailable,
            "policy_denied" => Self::Unauthorized,
            "node_unavailable" => Self::Unavailable,
            // Core-local classifications. These are stable tokens returned by
            // `CoreError::code()` in addition to the protocol vocabulary.
            // Authority loss groups with reauth/exit-4 failures.
            "authority_closed" => Self::Unauthorized,
            // A changed Host fingerprint is a refresh-class conflict, never a
            // grant revocation or an authentication shortcut.
            "host_fingerprint_mismatch" => Self::Conflict,
            // Core maps cache failures to action `retry`; a busy cache is the
            // transient case the cache contract keeps rebuildable.
            "cache_error" => Self::Unavailable,
            // Integrity/decoding failures are not authorization loss and do
            // not become automatic retries.
            "security_error" => Self::Internal,
            // Configuration failures are input errors: Core's action is
            // `fix_input` and its exit code is 2.
            "invalid_configuration"
            | "unreadable_config"
            | "invalid_syntax"
            | "invalid_url"
            | "invalid_tls"
            | "invalid_mode"
            | "invalid_mode_fields"
            | "authority_override" => Self::InvalidInput,
            "pairing_fenced" => Self::Cancelled,
            "pairing_committed_unavailable" | "pairing_committed_unconfirmed" => Self::Unavailable,
            "approval_rejected" => Self::Cancelled,
            "payload_too_large" => Self::PayloadTooLarge,
            "rate_limited" => Self::RateLimited,
            "unavailable" => Self::Unavailable,
            "internal_error" => Self::Internal,
            "stale_catalog" => Self::StaleCatalog,
            "not_open" => Self::NotOpen,
            "unknown_scenario" => Self::UnknownScenario,
            "tls_untrusted" => Self::TlsUntrusted,
            "local_network_denied" => Self::LocalNetworkDenied,
            "server_mismatch" => Self::ServerMismatch,
            "invitation_expired" => Self::InvitationExpired,
            "invitation_invalid" => Self::InvitationInvalid,
            "insecure_downgrade" => Self::InsecureDowngrade,
            _ => Self::Other,
        }
    }
}

/// One failure visible to a platform shell.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppError {
    /// Stable classification; never a formatted Host message.
    pub code: ErrorCode,
    /// True only when the same action may succeed unchanged.
    pub retryable: bool,
}

impl AppError {
    pub fn new(code: ErrorCode) -> Self {
        Self {
            code,
            retryable: code.is_retryable(),
        }
    }

    /// Classify one stable wire code.
    pub fn from_code(code: &str) -> Self {
        Self::new(ErrorCode::from_wire(code))
    }
}

impl std::fmt::Display for AppError {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str(self.code.as_str())
    }
}

impl std::error::Error for AppError {}

impl From<CoreError> for AppError {
    fn from(error: CoreError) -> Self {
        Self::from_code(error.code())
    }
}

impl From<crate::api::CoreError> for ErrorCode {
    fn from(error: crate::api::CoreError) -> Self {
        Self::from_wire(error.code())
    }
}

/// Result alias for projection-layer operations.
pub type AppResult<T> = Result<T, AppError>;

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn every_wire_code_round_trips_to_a_distinct_classification() {
        assert_eq!(
            ErrorCode::from_wire("invalid_argument"),
            ErrorCode::InvalidInput
        );
        assert_eq!(ErrorCode::from_wire("host_offline"), ErrorCode::HostOffline);
        assert_eq!(ErrorCode::from_wire("unknown"), ErrorCode::UnknownResult);
        assert_eq!(
            ErrorCode::from_wire("protocol_version_incompatible"),
            ErrorCode::ProtocolIncompatible
        );
        assert_eq!(ErrorCode::from_wire("never-seen"), ErrorCode::Other);
    }

    /// Swift `L10nKey` case returned by the base `switch self` arm of
    /// `ErrorCode.errorKey(surface:)` in
    /// `apps/ios/WhaleRein/Presentation/L10nKeys.swift`. The Python surface
    /// checker parses that switch so the two tables cannot drift.
    fn surface_case(code: ErrorCode) -> &'static str {
        match code {
            ErrorCode::InvalidInput
            | ErrorCode::SelectionRequired
            | ErrorCode::PayloadTooLarge
            | ErrorCode::UnknownScenario => "errorInvalidInput",
            ErrorCode::NotFound | ErrorCode::InstanceUnavailable | ErrorCode::Unavailable => {
                "errorUnavailable"
            }
            ErrorCode::Unauthorized | ErrorCode::AuthenticationRequired => "errorSecurity",
            ErrorCode::AuthorizationExpired => "errorAuthorizationExpired",
            ErrorCode::Revoked => "errorRevoked",
            ErrorCode::QuotaExhausted | ErrorCode::RateLimited => "errorQuotaExhausted",
            ErrorCode::DeviceQuotaExceeded => "errorDeviceQuotaExceeded",
            ErrorCode::RemovalReviewRequired => "cloudHostRemoveReview",
            ErrorCode::HostOffline | ErrorCode::ChannelMismatch => "errorHostOffline",
            ErrorCode::HostRejected | ErrorCode::Internal | ErrorCode::Other => "errorInternal",
            ErrorCode::Timeout | ErrorCode::UnknownResult => "errorTimeout",
            ErrorCode::Conflict | ErrorCode::StaleCatalog | ErrorCode::ApprovalDigestMismatch => {
                "errorConflict"
            }
            ErrorCode::Unsupported => "errorUnsupportedCapability",
            ErrorCode::ProtocolIncompatible => "errorProtocolIncompatible",
            ErrorCode::Cancelled => "errorCancelled",
            ErrorCode::NotPaired => "errorNotPaired",
            ErrorCode::NotOpen => "errorNotOpen",
            ErrorCode::TlsUntrusted => "errorTlsUntrusted",
            ErrorCode::LocalNetworkDenied => "errorLocalNetworkDenied",
            ErrorCode::ServerMismatch => "errorServerMismatch",
            ErrorCode::InvitationExpired => "pairingExpired",
            ErrorCode::InvitationInvalid => "pairingFailed",
            ErrorCode::InsecureDowngrade => "errorInsecureDowngrade",
        }
    }

    #[test]
    fn every_ios_surface_wire_code_maps_to_its_recorded_swift_case() {
        let surface: serde_json::Value = serde_json::from_str(include_str!(concat!(
            env!("CARGO_MANIFEST_DIR"),
            "/../../proto/v1/bindings/swift/ios-surface.json"
        )))
        .expect("ios surface JSON");
        assert_eq!(
            surface["schema"].as_str(),
            Some("whalerein/ios-surface/v2"),
            "ios-surface records the generated L10nKey vocabulary"
        );
        let entries = surface["errorCodes"]
            .as_object()
            .expect("ios surface errorCodes");
        let names: Vec<&str> = whalerein_proto::ALL_ERROR_CODES
            .iter()
            .map(|code| whalerein_proto::error_code_name(*code))
            .collect();
        assert_eq!(
            entries.len(),
            names.len(),
            "ios-surface must classify every wire code"
        );
        for name in names {
            let entry = entries
                .get(name)
                .unwrap_or_else(|| panic!("wire code {name} has no recorded Swift classification"));
            let expected = entry["swiftCase"]
                .as_str()
                .unwrap_or_else(|| panic!("{name} has no recorded swiftCase"));
            let mapped = ErrorCode::from_wire(name);
            assert_ne!(
                mapped,
                ErrorCode::Other,
                "wire code {name} has no explicit from_wire mapping"
            );
            assert_eq!(
                surface_case(mapped),
                expected,
                "wire code {name} mapped to {mapped:?} which Swift surfaces as {} instead of {expected}",
                surface_case(mapped)
            );
            let proto = whalerein_proto::ErrorCode::from_str_name(name)
                .unwrap_or_else(|| panic!("{name} is not a protocol error code"));
            let expected_action = entry["wireAction"]
                .as_str()
                .unwrap_or_else(|| panic!("{name} has no recorded wireAction"));
            assert_eq!(
                crate::api::error_code_action(proto),
                expected_action,
                "wire code {name} has a recorded wireAction that drifted from the shared action table"
            );
        }
    }

    /// Every stable code `CoreError::code()` can return, classified at the
    /// app-state boundary. Any new Core error code must be either added here
    /// with a deliberate classification or the sample/table test fails.
    const CORE_ERROR_CLASSIFICATIONS: &[(&str, ErrorCode)] = &[
        ("invalid_argument", ErrorCode::InvalidInput),
        ("not_found", ErrorCode::NotFound),
        ("unauthorized", ErrorCode::Unauthorized),
        ("authentication_required", ErrorCode::AuthenticationRequired),
        ("authorization_expired", ErrorCode::AuthorizationExpired),
        ("revoked", ErrorCode::Revoked),
        // Authority loss (deleted session, revoked grant or removed Host) is
        // an authorization outcome: Core's own exit code is 4 and its action
        // is `reauth`, matching Unauthorized.
        ("authority_closed", ErrorCode::Unauthorized),
        ("quota_exhausted", ErrorCode::QuotaExhausted),
        ("device_quota_exceeded", ErrorCode::DeviceQuotaExceeded),
        ("removal_review_required", ErrorCode::RemovalReviewRequired),
        ("host_offline", ErrorCode::HostOffline),
        ("rejected", ErrorCode::HostRejected),
        ("timeout", ErrorCode::Timeout),
        ("unknown", ErrorCode::UnknownResult),
        ("conflict", ErrorCode::Conflict),
        ("unsupported_capability", ErrorCode::Unsupported),
        (
            "protocol_version_incompatible",
            ErrorCode::ProtocolIncompatible,
        ),
        ("selection_required", ErrorCode::SelectionRequired),
        ("instance_unavailable", ErrorCode::InstanceUnavailable),
        ("payload_digest_mismatch", ErrorCode::ApprovalDigestMismatch),
        ("cancelled", ErrorCode::Cancelled),
        ("pairing_fenced", ErrorCode::Cancelled),
        ("pairing_committed_unavailable", ErrorCode::Unavailable),
        ("pairing_committed_unconfirmed", ErrorCode::Unavailable),
        // Fingerprint mismatch is a refresh-class conflict, never a grant
        // revocation or an authentication shortcut.
        ("host_fingerprint_mismatch", ErrorCode::Conflict),
        ("not_paired", ErrorCode::NotPaired),
        ("channel_mismatch", ErrorCode::ChannelMismatch),
        // Core maps cache failures to action `retry`; a busy cache is the
        // transient case the docs say stays rebuildable rather than terminal.
        ("cache_error", ErrorCode::Unavailable),
        // Integrity/decoding failures are not authorization loss and are not
        // treated as retryable; AppError has no dedicated security variant.
        ("security_error", ErrorCode::Internal),
        ("internal", ErrorCode::Internal),
        ("unavailable", ErrorCode::Unavailable),
        ("invalid_configuration", ErrorCode::InvalidInput),
        ("unreadable_config", ErrorCode::InvalidInput),
        ("invalid_syntax", ErrorCode::InvalidInput),
        ("invalid_url", ErrorCode::InvalidInput),
        ("invalid_tls", ErrorCode::InvalidInput),
        ("invalid_mode", ErrorCode::InvalidInput),
        ("invalid_mode_fields", ErrorCode::InvalidInput),
        ("authority_override", ErrorCode::InvalidInput),
        // Protocol ErrorCode variants that can cross Host, Source or Access.
        ("error_code_unspecified", ErrorCode::Internal),
        ("forbidden", ErrorCode::Unauthorized),
        ("expired", ErrorCode::Unavailable),
        ("approval_expired", ErrorCode::Conflict),
        ("approval_version_mismatch", ErrorCode::Conflict),
        ("approval_already_resolved", ErrorCode::Conflict),
        ("approval_unavailable", ErrorCode::Conflict),
        ("snapshot_required", ErrorCode::Unavailable),
        ("revocations_pending", ErrorCode::Unavailable),
        ("rate_limited", ErrorCode::RateLimited),
        ("payload_too_large", ErrorCode::PayloadTooLarge),
        ("route_stale", ErrorCode::Unavailable),
        ("policy_denied", ErrorCode::Unauthorized),
        ("node_unavailable", ErrorCode::Unavailable),
        ("channel_replaced", ErrorCode::Unavailable),
        ("approval_rejected", ErrorCode::Cancelled),
        // Standalone transport and invitation outcomes. Each has an explicit
        // recovery path in the shell, so none of them degrades into a generic
        // unavailable/conflict classification.
        ("tls_untrusted", ErrorCode::TlsUntrusted),
        ("local_network_denied", ErrorCode::LocalNetworkDenied),
        ("server_mismatch", ErrorCode::ServerMismatch),
        ("invitation_expired", ErrorCode::InvitationExpired),
        ("invitation_invalid", ErrorCode::InvitationInvalid),
        ("insecure_downgrade", ErrorCode::InsecureDowngrade),
    ];

    #[test]
    fn every_core_error_code_has_an_explicit_app_classification() {
        let expected: std::collections::BTreeMap<&str, ErrorCode> =
            CORE_ERROR_CLASSIFICATIONS.iter().copied().collect();
        let mut sampled = std::collections::BTreeSet::new();
        for error in CoreError::all_code_samples() {
            let wire = error.code();
            sampled.insert(wire);
            let mapped = ErrorCode::from_wire(wire);
            assert_ne!(
                mapped,
                ErrorCode::Other,
                "Core wire code {wire} has no explicit app-state classification"
            );
            let expected = expected.get(wire).unwrap_or_else(|| {
                panic!("Core wire code {wire} is missing from CORE_ERROR_CLASSIFICATIONS")
            });
            assert_eq!(
                mapped, *expected,
                "unexpected classification for Core wire code {wire}"
            );
        }
        let table: std::collections::BTreeSet<&str> = expected.keys().copied().collect();
        assert_eq!(
            sampled, table,
            "Core code samples and the classification table must cover the same codes"
        );
        assert!(
            AppError::from_code("cache_error").retryable,
            "a busy cache is retryable through Core's `retry` action"
        );
        assert!(
            !AppError::from_code("security_error").retryable,
            "integrity/decoding failures must not become automatic retries"
        );
    }

    const ALL: [ErrorCode; 35] = [
        ErrorCode::InvalidInput,
        ErrorCode::NotFound,
        ErrorCode::Unauthorized,
        ErrorCode::AuthenticationRequired,
        ErrorCode::AuthorizationExpired,
        ErrorCode::Revoked,
        ErrorCode::QuotaExhausted,
        ErrorCode::DeviceQuotaExceeded,
        ErrorCode::RemovalReviewRequired,
        ErrorCode::HostOffline,
        ErrorCode::HostRejected,
        ErrorCode::Timeout,
        ErrorCode::UnknownResult,
        ErrorCode::Conflict,
        ErrorCode::Unsupported,
        ErrorCode::ProtocolIncompatible,
        ErrorCode::SelectionRequired,
        ErrorCode::InstanceUnavailable,
        ErrorCode::ApprovalDigestMismatch,
        ErrorCode::Cancelled,
        ErrorCode::NotPaired,
        ErrorCode::ChannelMismatch,
        ErrorCode::PayloadTooLarge,
        ErrorCode::RateLimited,
        ErrorCode::Unavailable,
        ErrorCode::Internal,
        ErrorCode::StaleCatalog,
        ErrorCode::NotOpen,
        ErrorCode::UnknownScenario,
        ErrorCode::TlsUntrusted,
        ErrorCode::LocalNetworkDenied,
        ErrorCode::ServerMismatch,
        ErrorCode::InvitationExpired,
        ErrorCode::InvitationInvalid,
        ErrorCode::InsecureDowngrade,
    ];

    #[test]
    fn every_code_has_a_unique_round_tripping_wire_token() {
        let mut tokens = std::collections::BTreeSet::new();
        for code in ALL {
            let token = code.as_str();
            assert!(tokens.insert(token), "duplicate token {token}");
            assert_eq!(ErrorCode::from_wire(token), code, "token {token}");
        }
        assert_eq!(ErrorCode::from_wire("other"), ErrorCode::Other);
        assert_eq!(ErrorCode::Other.as_str(), "other");
    }

    #[test]
    fn retryability_is_limited_to_transient_failures() {
        for code in [
            ErrorCode::HostOffline,
            ErrorCode::Timeout,
            ErrorCode::UnknownResult,
            ErrorCode::Unavailable,
            ErrorCode::RateLimited,
            ErrorCode::QuotaExhausted,
            ErrorCode::ChannelMismatch,
            ErrorCode::AuthorizationExpired,
        ] {
            assert!(code.is_retryable(), "{code:?} should be retryable");
        }
        for code in [
            ErrorCode::InvalidInput,
            ErrorCode::NotFound,
            ErrorCode::Revoked,
            ErrorCode::NotPaired,
            ErrorCode::DeviceQuotaExceeded,
            ErrorCode::RemovalReviewRequired,
            ErrorCode::StaleCatalog,
            ErrorCode::NotOpen,
            ErrorCode::UnknownScenario,
        ] {
            assert!(!code.is_retryable(), "{code:?} should not be retryable");
        }
    }

    #[test]
    fn app_error_exposes_the_classified_code_only() {
        let error = AppError::from_code("host_offline");
        assert_eq!(error.code, ErrorCode::HostOffline);
        assert!(error.retryable);
        assert_eq!(error.to_string(), "host_offline");
        assert_eq!(AppError::new(ErrorCode::NotFound).to_string(), "not_found");
    }

    #[test]
    fn core_errors_are_classified_without_leaking_their_message() {
        let error: AppError = CoreError::HostOffline.into();
        assert_eq!(error.code, ErrorCode::HostOffline);
        let error: AppError = CoreError::Unsupported.into();
        assert_eq!(error.code, ErrorCode::Unsupported);
        assert_eq!(ErrorCode::from(CoreError::NotPaired), ErrorCode::NotPaired);
    }
}
