//! Typed contract classifications projected alongside the legacy wire strings.
//!
//! Shells render these enums instead of re-deriving a decision from a raw
//! string. Every enum owns one *total* wire parser: an unknown, empty or
//! future value degrades to its documented `Unknown`-style variant and never
//! fails a projection or panics.
//!
//! The records that carry them keep their original string field. The typed
//! field is additive (`#[serde(default)]`) so the CLI `whalerein/app-state/v1`
//! document and the Android bindings that only read it stay compatible.

use serde::{Deserialize, Serialize};

// ---------------------------------------------------------------------------
// Instance
// ---------------------------------------------------------------------------

/// Which Core client service backs this instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum InstanceServiceKind {
    #[default]
    Unknown,
    /// `whalerein_cloud`.
    Cloud,
    /// `standalone`.
    Standalone,
}

impl InstanceServiceKind {
    /// Total parser for the `service` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "whalerein_cloud" => Self::Cloud,
            "standalone" => Self::Standalone,
            _ => Self::Unknown,
        }
    }

    /// Legacy string form the `service` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Cloud => "whalerein_cloud",
            Self::Standalone => "standalone",
        }
    }
}

/// Core account lifecycle phase for this instance.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum InstanceAccountState {
    #[default]
    Unknown,
    NotApplicable,
    SignedIn,
    SignedOut,
}

impl InstanceAccountState {
    /// Total parser for the `account_state` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "not_applicable" => Self::NotApplicable,
            "signed_in" => Self::SignedIn,
            "signed_out" => Self::SignedOut,
            _ => Self::Unknown,
        }
    }

    /// Legacy string form the `account_state` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::NotApplicable => "not_applicable",
            Self::SignedIn => "signed_in",
            Self::SignedOut => "signed_out",
        }
    }
}

/// Device access lifecycle for this instance's Cloud identity.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum InstanceDeviceAccess {
    #[default]
    Unknown,
    Unpaired,
    Ready,
    RevocationPending,
    Revoked,
    Unavailable,
    SignInRequired,
}

impl InstanceDeviceAccess {
    /// Total parser for the `device_access` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "unpaired" => Self::Unpaired,
            "ready" => Self::Ready,
            "revocation_pending" => Self::RevocationPending,
            "revoked" => Self::Revoked,
            "unavailable" => Self::Unavailable,
            "sign_in_required" => Self::SignInRequired,
            _ => Self::Unknown,
        }
    }

    /// Legacy string form the `device_access` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Unpaired => "unpaired",
            Self::Ready => "ready",
            Self::RevocationPending => "revocation_pending",
            Self::Revoked => "revoked",
            Self::Unavailable => "unavailable",
            Self::SignInRequired => "sign_in_required",
        }
    }
}

// ---------------------------------------------------------------------------
// Host connection
// ---------------------------------------------------------------------------

/// Authoritative connection state of one authorized Host.
///
/// [`Self::NeverOpened`] replaces the old `connection_state: None`: a Host the
/// monitor has not opened yet is distinct from one that reported a terminal
/// state.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum HostConnectionState {
    #[default]
    NeverOpened,
    Disconnected,
    Connecting,
    Connected,
    Reconnecting,
    Offline,
    Revoked,
}

impl HostConnectionState {
    /// Total parser for the `connection_state` wire string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "disconnected" => Self::Disconnected,
            "connecting" => Self::Connecting,
            "connected" => Self::Connected,
            "reconnecting" => Self::Reconnecting,
            "offline" => Self::Offline,
            "revoked" => Self::Revoked,
            _ => Self::NeverOpened,
        }
    }

    /// Legacy string form the `connection_state` field still carries. Empty
    /// for [`Self::NeverOpened`], which the old field encoded as `None`.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::NeverOpened => "",
            Self::Disconnected => "disconnected",
            Self::Connecting => "connecting",
            Self::Connected => "connected",
            Self::Reconnecting => "reconnecting",
            Self::Offline => "offline",
            Self::Revoked => "revoked",
        }
    }

    /// Exhaustive projection of the runtime connection state.
    pub(crate) fn from_runtime(state: crate::runtime::ConnectionState) -> Self {
        match state {
            crate::runtime::ConnectionState::Disconnected => Self::Disconnected,
            crate::runtime::ConnectionState::Connecting => Self::Connecting,
            crate::runtime::ConnectionState::Connected => Self::Connected,
            crate::runtime::ConnectionState::Reconnecting => Self::Reconnecting,
            crate::runtime::ConnectionState::Offline => Self::Offline,
            crate::runtime::ConnectionState::Revoked => Self::Revoked,
        }
    }
}

// ---------------------------------------------------------------------------
// Cloud
// ---------------------------------------------------------------------------

/// Final Cloud-directory classification for one computer.
///
/// This is the single owner of the rule that decides whether the device may
/// open a computer directly (`Authorized`), must connect first (`Eligible`), or
/// cannot act on it at all (`Unavailable`). Shells render it; they never
/// reconstruct it from `device_access`, `enrollment_state` or `enrolled`.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudHostAccess {
    #[default]
    Unavailable,
    Authorized {
        online: bool,
    },
    Eligible {
        online: bool,
    },
}

impl CloudHostAccess {
    /// Classify one Cloud-directory row.
    ///
    /// The exact rule previously hand-written in the iOS shell:
    /// a disabled enrollment is never actionable, a confirmed device grant is
    /// authorized, a revoked/pending/unavailable grant is not, an absent grant
    /// requires connect when the computer is pairing-eligible, and an
    /// unrecognized `device_access` falls back to the enrolled/pairing-eligible
    /// evidence. `online` is carried through untouched for display.
    pub fn classify(
        enrollment_state: &str,
        device_access: &str,
        enrolled: bool,
        pairing_eligible: bool,
        online: bool,
    ) -> Self {
        if enrollment_state == "enrollment_disabled" {
            return Self::Unavailable;
        }
        match device_access {
            "ready" | "granted" => Self::Authorized { online },
            "revoked" | "revocation_pending" | "unavailable" => Self::Unavailable,
            "absent" | "pending" | "none" => Self::pairing(pairing_eligible, online),
            _ if enrolled => Self::Authorized { online },
            _ => Self::pairing(pairing_eligible, online),
        }
    }

    fn pairing(pairing_eligible: bool, online: bool) -> Self {
        if pairing_eligible {
            Self::Eligible { online }
        } else {
            Self::Unavailable
        }
    }
}

/// Display state for one computer row in the Cloud directory, resolved once by
/// Core by joining Cloud access/presence with this device's Host connection.
///
/// Shells render this enum directly instead of joining `ShellSnapshot.hosts`
/// inside a view.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudHostDisplayState {
    #[default]
    Offline,
    Online,
    Connecting,
    Reconnecting,
    /// Local connection failed with a normalized diagnostic error code
    /// (for example `"revoked"` or `"host_offline"`).
    ConnectionError {
        code: String,
    },
    /// The computer is disabled or not usable from this device.
    Unavailable,
}

/// Scoped Cloud surface that produced [`CloudSnapshot::error`].
#[derive(Debug, Clone, Copy, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudErrorScope {
    Auth,
    Account,
    Signout,
    Sessions,
    Revoke,
    Directory,
    Devices,
    Connect,
}

/// Classification of one registered Cloud client device.
///
/// Central reports `state` as free-form text, so anything outside the known
/// vocabulary stays [`Self::Unknown`] instead of being guessed as active.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudClientDeviceState {
    #[default]
    Unknown,
    Active,
    Pending,
    Revoked,
}

impl CloudClientDeviceState {
    /// Total parser for the free-form `state` wire string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "active" => Self::Active,
            "pending" => Self::Pending,
            "revoked" => Self::Revoked,
            _ => Self::Unknown,
        }
    }

    /// Wire form the `state` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Unknown => "",
            Self::Active => "active",
            Self::Pending => "pending",
            Self::Revoked => "revoked",
        }
    }

    /// Whether the device counts as active in the workspace quota.
    pub fn is_active(self) -> bool {
        self == Self::Active
    }
}

// ---------------------------------------------------------------------------
// Session management / retained journals
// ---------------------------------------------------------------------------

/// Agent availability as reported by the Host inventory.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AgentAvailability {
    /// A value this build cannot classify. Never claims reachability.
    #[default]
    Unspecified,
    Online,
    Offline,
    /// Legacy: reachable, but its last inventory was incomplete or a fence advanced.
    Stale,
    /// Enabled, but needs attention on the Host (conflict or setup issue).
    Unavailable,
    /// Registered on the Host, but not enabled for remote control.
    Disabled,
}

impl AgentAvailability {
    /// Total parser for the `availability` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "online" => Self::Online,
            "offline" => Self::Offline,
            "stale" => Self::Stale,
            "unavailable" => Self::Unavailable,
            "disabled" => Self::Disabled,
            _ => Self::Unspecified,
        }
    }

    /// Legacy string form the `availability` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Unspecified => "unspecified",
            Self::Online => "online",
            Self::Offline => "offline",
            Self::Stale => "stale",
            Self::Unavailable => "unavailable",
            Self::Disabled => "disabled",
        }
    }
}

impl From<crate::api::SourceAvailability> for AgentAvailability {
    fn from(value: crate::api::SourceAvailability) -> Self {
        match value {
            crate::api::SourceAvailability::Unspecified => Self::Unspecified,
            crate::api::SourceAvailability::Online => Self::Online,
            crate::api::SourceAvailability::Offline => Self::Offline,
            crate::api::SourceAvailability::Stale => Self::Stale,
            crate::api::SourceAvailability::Unavailable => Self::Unavailable,
            crate::api::SourceAvailability::Disabled => Self::Disabled,
        }
    }
}

/// Which create/fork operation a retained confirmed result came from.
///
/// Core writes only `create` or `fork`. The parser is total for completeness;
/// an unrecognized journal value is treated as `Create`, the earlier flow.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum RetainedMutationKind {
    #[default]
    Create,
    Fork,
}

impl RetainedMutationKind {
    /// Total parser for the `kind` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "fork" => Self::Fork,
            _ => Self::Create,
        }
    }

    /// Legacy string form the `kind` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Create => "create",
            Self::Fork => "fork",
        }
    }
}

/// Kind of one journaled retained operation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum RetainedOperationKind {
    Send,
    Control,
    Pairing,
    #[default]
    Unknown,
}

impl RetainedOperationKind {
    /// Total parser for the `kind` wire/legacy string.
    pub fn from_wire(value: &str) -> Self {
        match value {
            "send" => Self::Send,
            "control" => Self::Control,
            "pairing" => Self::Pairing,
            _ => Self::Unknown,
        }
    }

    /// Legacy string form the `kind` field still carries.
    pub fn as_wire(self) -> &'static str {
        match self {
            Self::Send => "send",
            Self::Control => "control",
            Self::Pairing => "pairing",
            Self::Unknown => "",
        }
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    fn assert_round_trip<T: Copy + PartialEq + std::fmt::Debug>(
        value: T,
        wire: &str,
        parse: impl Fn(&str) -> T,
        as_wire: impl Fn(T) -> &'static str,
    ) {
        assert_eq!(parse(wire), value, "parse {wire}");
        assert_eq!(as_wire(value), wire, "as_wire {value:?}");
        assert_eq!(parse(as_wire(value)), value, "round trip {value:?}");
    }

    #[test]
    fn instance_service_kind_round_trips_and_degrades() {
        assert_round_trip(
            InstanceServiceKind::Cloud,
            "whalerein_cloud",
            InstanceServiceKind::from_wire,
            InstanceServiceKind::as_wire,
        );
        assert_round_trip(
            InstanceServiceKind::Standalone,
            "standalone",
            InstanceServiceKind::from_wire,
            InstanceServiceKind::as_wire,
        );
        assert_eq!(
            InstanceServiceKind::from_wire("future_service"),
            InstanceServiceKind::Unknown
        );
        assert_eq!(
            InstanceServiceKind::from_wire(""),
            InstanceServiceKind::Unknown
        );
        assert_eq!(InstanceServiceKind::default(), InstanceServiceKind::Unknown);
    }

    #[test]
    fn instance_account_state_round_trips_and_degrades() {
        for (value, wire) in [
            (InstanceAccountState::NotApplicable, "not_applicable"),
            (InstanceAccountState::SignedIn, "signed_in"),
            (InstanceAccountState::SignedOut, "signed_out"),
        ] {
            assert_round_trip(
                value,
                wire,
                InstanceAccountState::from_wire,
                InstanceAccountState::as_wire,
            );
        }
        assert_eq!(
            InstanceAccountState::from_wire("future_phase"),
            InstanceAccountState::Unknown
        );
        assert_eq!(
            InstanceAccountState::from_wire(""),
            InstanceAccountState::Unknown
        );
        assert_eq!(
            InstanceAccountState::default(),
            InstanceAccountState::Unknown
        );
    }

    #[test]
    fn instance_device_access_round_trips_and_degrades() {
        for (value, wire) in [
            (InstanceDeviceAccess::Unpaired, "unpaired"),
            (InstanceDeviceAccess::Ready, "ready"),
            (
                InstanceDeviceAccess::RevocationPending,
                "revocation_pending",
            ),
            (InstanceDeviceAccess::Revoked, "revoked"),
            (InstanceDeviceAccess::Unavailable, "unavailable"),
            (InstanceDeviceAccess::SignInRequired, "sign_in_required"),
        ] {
            assert_round_trip(
                value,
                wire,
                InstanceDeviceAccess::from_wire,
                InstanceDeviceAccess::as_wire,
            );
        }
        assert_eq!(
            InstanceDeviceAccess::from_wire("future_access"),
            InstanceDeviceAccess::Unknown
        );
        assert_eq!(
            InstanceDeviceAccess::from_wire(""),
            InstanceDeviceAccess::Unknown
        );
        assert_eq!(
            InstanceDeviceAccess::default(),
            InstanceDeviceAccess::Unknown
        );
    }

    #[test]
    fn host_connection_state_round_trips_and_degrades() {
        for (value, wire) in [
            (HostConnectionState::Disconnected, "disconnected"),
            (HostConnectionState::Connecting, "connecting"),
            (HostConnectionState::Connected, "connected"),
            (HostConnectionState::Reconnecting, "reconnecting"),
            (HostConnectionState::Offline, "offline"),
            (HostConnectionState::Revoked, "revoked"),
        ] {
            assert_round_trip(
                value,
                wire,
                HostConnectionState::from_wire,
                HostConnectionState::as_wire,
            );
        }
        // `NeverOpened` was the old `None`, so it has no wire form.
        assert_eq!(
            HostConnectionState::from_wire(""),
            HostConnectionState::NeverOpened
        );
        assert_eq!(
            HostConnectionState::from_wire("never_opened"),
            HostConnectionState::NeverOpened
        );
        assert_eq!(
            HostConnectionState::from_wire("future_state"),
            HostConnectionState::NeverOpened
        );
        assert_eq!(
            HostConnectionState::default(),
            HostConnectionState::NeverOpened
        );
    }

    #[test]
    fn host_connection_state_projects_every_runtime_state() {
        use crate::runtime::ConnectionState;
        for (runtime, expected) in [
            (
                ConnectionState::Disconnected,
                HostConnectionState::Disconnected,
            ),
            (ConnectionState::Connecting, HostConnectionState::Connecting),
            (ConnectionState::Connected, HostConnectionState::Connected),
            (
                ConnectionState::Reconnecting,
                HostConnectionState::Reconnecting,
            ),
            (ConnectionState::Offline, HostConnectionState::Offline),
            (ConnectionState::Revoked, HostConnectionState::Revoked),
        ] {
            assert_eq!(HostConnectionState::from_runtime(runtime), expected);
            assert_eq!(
                HostConnectionState::from_wire(runtime.as_str()),
                expected,
                "runtime string also parses"
            );
        }
    }

    /// Table-driven truth table for the single Cloud-directory access rule.
    ///
    /// Columns: enrollment_state, device_access, enrolled, pairing_eligible,
    /// online, expected.
    #[test]
    fn cloud_host_access_truth_table() {
        use CloudHostAccess::{Authorized, Eligible, Unavailable};
        let cases: &[(&str, &str, bool, bool, bool, CloudHostAccess)] = &[
            // An enrollment-disabled computer is never actionable, whatever the
            // device grant says.
            (
                "enrollment_disabled",
                "ready",
                true,
                true,
                true,
                Unavailable,
            ),
            (
                "enrollment_disabled",
                "granted",
                true,
                true,
                false,
                Unavailable,
            ),
            (
                "enrollment_disabled",
                "absent",
                true,
                true,
                true,
                Unavailable,
            ),
            // A confirmed device grant opens directly and preserves online.
            (
                "enrolled",
                "ready",
                true,
                false,
                true,
                Authorized { online: true },
            ),
            (
                "enrolled",
                "ready",
                true,
                false,
                false,
                Authorized { online: false },
            ),
            (
                "enrolled",
                "granted",
                true,
                false,
                true,
                Authorized { online: true },
            ),
            (
                "eligible",
                "granted",
                false,
                true,
                false,
                Authorized { online: false },
            ),
            // Terminal device grants cannot be opened.
            ("enrolled", "revoked", true, true, true, Unavailable),
            (
                "enrolled",
                "revocation_pending",
                true,
                true,
                true,
                Unavailable,
            ),
            ("enrolled", "unavailable", true, true, true, Unavailable),
            // No device grant: pairing eligibility, not enrollment, decides,
            // and online is carried through for display.
            (
                "enrolled",
                "absent",
                true,
                true,
                true,
                Eligible { online: true },
            ),
            (
                "enrolled",
                "absent",
                true,
                true,
                false,
                Eligible { online: false },
            ),
            ("enrolled", "absent", true, false, true, Unavailable),
            (
                "enrolled",
                "pending",
                true,
                true,
                true,
                Eligible { online: true },
            ),
            ("enrolled", "none", true, false, false, Unavailable),
            (
                "eligible",
                "none",
                false,
                true,
                true,
                Eligible { online: true },
            ),
            ("eligible", "none", false, false, true, Unavailable),
            // An unrecognized device-access value falls back to the enrollment
            // and pairing evidence.
            (
                "enrolled",
                "future_grant",
                true,
                true,
                true,
                Authorized { online: true },
            ),
            (
                "enrolled",
                "future_grant",
                true,
                false,
                true,
                Authorized { online: true },
            ),
            (
                "eligible",
                "future_grant",
                false,
                true,
                false,
                Eligible { online: false },
            ),
            ("eligible", "future_grant", false, false, true, Unavailable),
            (
                "enrollment_disabled",
                "future_grant",
                true,
                true,
                true,
                Unavailable,
            ),
        ];
        for &(enrollment_state, device_access, enrolled, pairing_eligible, online, expected) in
            cases
        {
            assert_eq!(
                CloudHostAccess::classify(
                    enrollment_state,
                    device_access,
                    enrolled,
                    pairing_eligible,
                    online
                ),
                expected,
                "enrollment={enrollment_state} access={device_access} enrolled={enrolled} \
                 pairing_eligible={pairing_eligible} online={online}"
            );
        }
        assert_eq!(CloudHostAccess::default(), Unavailable);
    }

    #[test]
    fn cloud_client_device_state_round_trips_and_degrades() {
        for (value, wire) in [
            (CloudClientDeviceState::Active, "active"),
            (CloudClientDeviceState::Pending, "pending"),
            (CloudClientDeviceState::Revoked, "revoked"),
        ] {
            assert_round_trip(
                value,
                wire,
                CloudClientDeviceState::from_wire,
                CloudClientDeviceState::as_wire,
            );
        }
        assert_eq!(
            CloudClientDeviceState::from_wire("future_state"),
            CloudClientDeviceState::Unknown
        );
        assert_eq!(
            CloudClientDeviceState::from_wire(""),
            CloudClientDeviceState::Unknown
        );
        assert_eq!(
            CloudClientDeviceState::default(),
            CloudClientDeviceState::Unknown
        );
        assert!(CloudClientDeviceState::Active.is_active());
        for state in [
            CloudClientDeviceState::Pending,
            CloudClientDeviceState::Revoked,
            CloudClientDeviceState::Unknown,
        ] {
            assert!(!state.is_active());
        }
    }

    #[test]
    fn agent_availability_round_trips_and_degrades() {
        for (value, wire) in [
            (AgentAvailability::Unspecified, "unspecified"),
            (AgentAvailability::Online, "online"),
            (AgentAvailability::Offline, "offline"),
            (AgentAvailability::Stale, "stale"),
        ] {
            assert_round_trip(
                value,
                wire,
                AgentAvailability::from_wire,
                AgentAvailability::as_wire,
            );
        }
        assert_eq!(
            AgentAvailability::from_wire("future_availability"),
            AgentAvailability::Unspecified
        );
        assert_eq!(
            AgentAvailability::from_wire(""),
            AgentAvailability::Unspecified
        );
        assert_eq!(AgentAvailability::default(), AgentAvailability::Unspecified);
        assert_eq!(
            AgentAvailability::from(crate::api::SourceAvailability::Online),
            AgentAvailability::Online
        );
        assert_eq!(
            AgentAvailability::from(crate::api::SourceAvailability::Stale),
            AgentAvailability::Stale
        );
    }

    #[test]
    fn retained_mutation_kind_round_trips_and_degrades() {
        assert_round_trip(
            RetainedMutationKind::Create,
            "create",
            RetainedMutationKind::from_wire,
            RetainedMutationKind::as_wire,
        );
        assert_round_trip(
            RetainedMutationKind::Fork,
            "fork",
            RetainedMutationKind::from_wire,
            RetainedMutationKind::as_wire,
        );
        assert_eq!(
            RetainedMutationKind::from_wire(""),
            RetainedMutationKind::Create
        );
        assert_eq!(
            RetainedMutationKind::from_wire("future_kind"),
            RetainedMutationKind::Create
        );
        assert_eq!(
            RetainedMutationKind::default(),
            RetainedMutationKind::Create
        );
    }

    #[test]
    fn retained_operation_kind_round_trips_and_degrades() {
        for (value, wire) in [
            (RetainedOperationKind::Send, "send"),
            (RetainedOperationKind::Control, "control"),
            (RetainedOperationKind::Pairing, "pairing"),
        ] {
            assert_round_trip(
                value,
                wire,
                RetainedOperationKind::from_wire,
                RetainedOperationKind::as_wire,
            );
        }
        assert_eq!(
            RetainedOperationKind::from_wire("future_kind"),
            RetainedOperationKind::Unknown
        );
        assert_eq!(
            RetainedOperationKind::from_wire(""),
            RetainedOperationKind::Unknown
        );
        assert_eq!(
            RetainedOperationKind::default(),
            RetainedOperationKind::Unknown
        );
    }

    #[test]
    fn typed_enums_serialize_as_snake_case_and_default_when_missing() {
        let value = serde_json::json!({
            "service": InstanceServiceKind::Cloud,
            "account": InstanceAccountState::NotApplicable,
            "access": CloudHostAccess::Eligible { online: true },
            "device": CloudClientDeviceState::Active,
            "availability": AgentAvailability::Online,
            "mutation": RetainedMutationKind::Fork,
            "operation": RetainedOperationKind::Send,
            "connection": HostConnectionState::NeverOpened,
        });
        assert_eq!(value["service"], "cloud");
        assert_eq!(value["account"], "not_applicable");
        assert_eq!(value["access"]["eligible"]["online"], true);
        assert_eq!(value["device"], "active");
        assert_eq!(value["availability"], "online");
        assert_eq!(value["mutation"], "fork");
        assert_eq!(value["operation"], "send");
        assert_eq!(value["connection"], "never_opened");

        #[derive(Deserialize)]
        struct Optional {
            #[serde(default)]
            service: InstanceServiceKind,
            #[serde(default)]
            connection: HostConnectionState,
        }
        let parsed: Optional = serde_json::from_str("{}").expect("defaults");
        assert_eq!(parsed.service, InstanceServiceKind::Unknown);
        assert_eq!(parsed.connection, HostConnectionState::NeverOpened);
    }
}
