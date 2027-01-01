//! Shell, Cloud account, pairing, retained-operation, and diagnostics snapshot types.

use serde::{Deserialize, Serialize};

use super::{
    AppCachedMessageEvidence, AppCommandView, AppMessageRead, AppSendReply, CloudClientDeviceState,
    CloudErrorScope, CloudHostAccess, CloudHostDisplayState, HostConnectionState,
    InstanceAccountState, InstanceDeviceAccess, InstanceServiceKind, PushSnapshot,
    RetainedOperationKind, SessionRef, TimelineItem,
};
use crate::app_state::error::{AppError, ErrorCode};

// ---------------------------------------------------------------------------
// Shell
// ---------------------------------------------------------------------------

/// Core-owned authorization lifecycle state.
///
/// Terminal authorization failures are projected here so every client can
/// derive "revoked" or "upgrade required" without reconstructing it from
/// action errors.
#[derive(Default, Clone, PartialEq, Eq, Debug, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AccessState {
    #[default]
    None,
    Revoked,
    UpgradeRequired(AppError),
}

/// Pairing/account view of the shell.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum AuthState {
    #[default]
    Unknown,
    SignedOut,
    /// Cloud account present, device not yet paired with a Host.
    SignedIn,
    /// Device paired with at least one Host.
    Paired,
}

/// Core-owned business landing state for the shell root.
///
/// The shell renders one root surface from this projection instead of running a
/// parallel root state machine over auth, access and the Host list. Shells keep
/// only presentation overrides that Core cannot observe (pre-bridge Keychain or
/// configuration failures, UI restore timing, modal presentation and the
/// shell-owned "no sessions" state).
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum ShellLandingState {
    /// No local projection is available yet (cold start, nothing cached).
    #[default]
    Restoring,
    /// Terminal authorization failure.
    Revoked,
    /// Peer protocol is incompatible; the shell shows the upgrade surface.
    UpgradeRequired { error: AppError },
    /// Signed out, or signed in with no paired Host: the shell offers the
    /// account/pairing entry surfaces.
    Unpaired,
    /// Cloud account present, no paired Host yet.
    SignedIn,
    /// At least one paired Host; `active_host_id` is Core's single answer for
    /// the Host the shell should show, and `landing_session` is Policy A.
    Paired {
        active_host_id: String,
        landing_session: Option<SessionRef>,
    },
}

impl ShellLandingState {
    /// The active Host Core says the shell should show, when the landing is
    /// paired.
    pub fn active_host_id(&self) -> Option<&str> {
        match self {
            Self::Paired { active_host_id, .. } => Some(active_host_id.as_str()),
            _ => None,
        }
    }

    /// Policy A: the session the shell may open directly on cold launch.
    pub fn landing_session(&self) -> Option<&SessionRef> {
        match self {
            Self::Paired {
                landing_session, ..
            } => landing_session.as_ref(),
            _ => None,
        }
    }
}

/// One pending native Cloud sign-in attempt. Only the hosted URL and the
/// attempt identity cross the boundary; PKCE material and the local credential
/// stay in Core's secret store.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAuthAttemptInfo {
    pub url: String,
    pub attempt_id: String,
}

/// The verified Cloud account and workspace bound to this instance.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAccountProfile {
    pub account_id: String,
    pub email: String,
    pub issuer: String,
    pub subject: String,
    pub workspace_id: String,
}

/// One Cloud app session visible to the signed-in account. No token is exposed.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudAccountSessionInfo {
    pub session_id: String,
    pub instance_id: String,
    pub expires_at: u64,
    pub state: String,
}

/// One computer in the signed-in account's Cloud directory.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudDirectoryHostEntry {
    pub host_id: String,
    pub display_name: String,
    pub agent_count: u32,
    pub connected_clients: u32,
    pub summary_observed_at_unix_ms: i64,
    pub summary_stale: bool,
    pub enrolled: bool,
    pub online: bool,
    pub presence: String,
    pub observation: String,
    pub enrollment_state: String,
    pub pairing_eligible: bool,
    pub device_access: String,
    /// Final Cloud-directory classification derived from the fields above by
    /// [`CloudHostAccess::classify`]. Shells render this instead of
    /// reconstructing the permission decision from the raw strings.
    #[serde(default)]
    pub access: CloudHostAccess,
    /// The row's display state, resolved once by Core by joining Cloud
    /// access/presence with this device's Host connection snapshot.
    ///
    /// Shells render this enum directly instead of joining `ShellSnapshot.hosts`.
    #[serde(default)]
    pub display_state: CloudHostDisplayState,
    /// The row's displayed online signal (`display_state == Online`), resolved
    /// once by Core.
    #[serde(default)]
    pub displayed_online: bool,
    /// Whether the removal affordance is offered for this row.
    ///
    /// Removing a computer this device can currently reach would strand the
    /// open installation, so removal is offered exactly while the row is not
    /// displayed online.
    #[serde(default)]
    pub can_remove: bool,
}

/// One registered client device in the signed-in Cloud workspace.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudClientDeviceInfo {
    pub client_id: String,
    pub device_name: String,
    pub platform: String,
    pub state: String,
    pub created_at: String,
    pub last_seen_at: String,
    pub is_current: bool,
    /// Typed classification of the free-form `state` text.
    #[serde(default)]
    pub state_kind: CloudClientDeviceState,
}

/// The result of connecting one eligible Cloud computer. The access URL and
/// any device token remain inside Core.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudConnectOutcome {
    pub operation_id: Option<String>,
    pub host_id: String,
    pub device_id: String,
    pub fingerprint: String,
}

/// Typed lifecycle phase of the Cloud domain.
///
/// The store derives it from its internal identity state so a shell renders the
/// phase instead of reconstructing it from `account`, `auth_attempt` and
/// `logout_pending`. The variants are total over the states the store
/// distinguishes:
///
/// - [`CloudPhase::SignedOut`]: no retained account and no open attempt.
/// - [`CloudPhase::Starting`]: a native authorization-code attempt is open;
///   Core holds the PKCE material and the hosted URL.
/// - [`CloudPhase::SignedIn`]: a verified account is bound to this instance.
/// - [`CloudPhase::Ending`]: the local account ended and the retained review
///   rows stay visible; `logout_pending` says whether a remote sign-out still
///   needs confirmation.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudPhase {
    #[default]
    SignedOut,
    Starting,
    SignedIn,
    Ending,
}

/// The one Core landing rule's answer for a fresh Cloud directory.
///
/// [`CloudLandingAction::classify`] computes it; shells act on it only when
/// [`CloudSnapshot::directory_fresh`] is set.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudLandingAction {
    /// Zero or several online computers, or a sole online computer that is not
    /// actionable (including an unrecognized wire value Core classified as
    /// unavailable).
    #[default]
    ShowPicker,
    /// The sole online computer already has a confirmed device grant; open it.
    OpenAuthorized { host_id: String },
    /// The sole online computer is pairing-eligible; connect it through Core.
    AutoConnect { host_id: String },
}

impl CloudLandingAction {
    /// The single landing rule over an already-classified Cloud directory.
    ///
    /// Exactly one online computer decides the landing: an authorized
    /// [`CloudHostAccess::Authorized`][crate::app_state::CloudHostAccess]
    /// row opens directly and a pairing-eligible row connects through Core.
    /// Every other shape — zero online computers, more than one, or a sole
    /// online computer that is [`CloudHostAccess::Unavailable`][crate::app_state::CloudHostAccess]
    /// (which also covers unknown wire values) — shows the picker.
    pub fn classify(directory: &[CloudDirectoryHostEntry]) -> Self {
        let mut online = directory.iter().filter(|entry| entry.online);
        let Some(sole) = online.next() else {
            return Self::ShowPicker;
        };
        if online.next().is_some() {
            return Self::ShowPicker;
        }
        match sole.access {
            CloudHostAccess::Authorized { .. } => Self::OpenAuthorized {
                host_id: sole.host_id.clone(),
            },
            CloudHostAccess::Eligible { .. } => Self::AutoConnect {
                host_id: sole.host_id.clone(),
            },
            CloudHostAccess::Unavailable => Self::ShowPicker,
        }
    }

    /// The landing rule over the **projected** Cloud directory.
    ///
    /// [`Self::classify`] is the pre-overlay rule over raw Cloud presence used
    /// by [`crate::app_state::stores::cloud::CloudStore`] before this device's
    /// Host connection is joined in. Once [`ShellStore::snapshot`] has applied
    /// the connection overlay, `displayed_online` is the authoritative presence
    /// signal and this method recomputes the same landing shape from it:
    /// exactly one displayed-online authorized computer opens directly, one
    /// displayed-online pairing-eligible computer connects, and every other
    /// shape shows the picker. `Connecting`/`Reconnecting` are not displayed
    /// online (the connection overlay wins), so a host mid-connect does not
    /// auto-open before it is reachable.
    ///
    /// [`ShellStore::snapshot`]: crate::app_state::stores::shell::ShellStore::snapshot
    pub fn classify_projected(directory: &[CloudDirectoryHostEntry]) -> Self {
        let mut online = directory.iter().filter(|entry| entry.displayed_online);
        let Some(sole) = online.next() else {
            return Self::ShowPicker;
        };
        if online.next().is_some() {
            return Self::ShowPicker;
        }
        match sole.access {
            CloudHostAccess::Authorized { .. } => Self::OpenAuthorized {
                host_id: sole.host_id.clone(),
            },
            CloudHostAccess::Eligible { .. } => Self::AutoConnect {
                host_id: sole.host_id.clone(),
            },
            CloudHostAccess::Unavailable => Self::ShowPicker,
        }
    }
}

/// State of the device-quota connect retry Core owns end to end.
///
/// When [`crate::app_state::AppAction::ConnectCloud`] fails on the workspace
/// device quota, Core remembers the computer. A confirmed
/// [`crate::app_state::AppAction::CloudRevokeDevice`] retries that connect once,
/// so the shell renders this projection instead of sequencing the retry.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Default, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum CloudDeviceRemovalRetryState {
    /// Waiting for the user to remove a device in the workspace.
    #[default]
    Waiting,
    /// A device removal was confirmed and Core is retrying the connect.
    Connecting,
}

/// The device-quota connect retry Core is holding for one computer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudDeviceRemovalRetry {
    /// Computer whose connect hit the workspace device quota.
    pub host_id: String,
    /// Whether the shell is waiting for a device removal or Core is retrying.
    pub state: CloudDeviceRemovalRetryState,
}

/// Cloud account, sign-in attempt and directory projection.
///
/// The whole Cloud domain lives in `app_state`: shells dispatch
/// [`crate::app_state::AppAction`] cloud intents and render this record. Errors
/// are scoped by the operation that failed so one section can report a problem
/// without hiding the rest of the shell.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct CloudSnapshot {
    /// A Cloud operation is in flight.
    pub loading: bool,
    /// `ios` or `android` for the attempt that started.
    pub platform: String,
    /// Cloud environment the attempt belongs to (`production`, `staging`, ...).
    pub environment: String,
    /// Typed lifecycle phase derived from the store identity.
    #[serde(default)]
    pub phase: CloudPhase,
    /// Pending native sign-in attempt, when one exists.
    pub auth_attempt: Option<CloudAuthAttemptInfo>,
    /// Verified account retained by this instance.
    pub account: Option<CloudAccountProfile>,
    /// A local sign-out still needs remote confirmation.
    pub logout_pending: bool,
    /// Identity of the Cloud app session this instance holds.
    pub current_session_id: Option<String>,
    /// Account app sessions, newest first as reported by Cloud.
    pub sessions: Vec<CloudAccountSessionInfo>,
    /// The account's Cloud computer directory.
    pub directory: Vec<CloudDirectoryHostEntry>,
    /// True once a directory read for the current account and generation
    /// completed. A stale, superseded or failed read never sets it, so shells
    /// gate Host actions on it instead of tracking their own freshness.
    #[serde(default)]
    pub directory_fresh: bool,
    /// Landing decision for a fresh directory, from the one Core rule
    /// [`CloudLandingAction::classify`].
    #[serde(default)]
    pub landing: CloudLandingAction,
    /// Registered client devices in the signed-in Cloud workspace.
    pub devices: Vec<CloudClientDeviceInfo>,
    /// Maximum active client devices allowed in this workspace (0 if unknown).
    pub device_limit: u32,
    /// Number of currently active client devices in this workspace.
    pub active_device_count: u32,
    /// Computer currently being connected through Core.
    pub connecting_host_id: Option<String>,
    /// Result of the last confirmed Cloud computer connection.
    pub last_connect: Option<CloudConnectOutcome>,
    /// Device-quota connect retry Core is holding, waiting for or performing a
    /// device removal.
    #[serde(default)]
    pub removal_retry: Option<CloudDeviceRemovalRetry>,
    /// Result of the last explicit Cloud Host revocation.
    pub last_revocation_state: Option<String>,
    /// Last Cloud failure, scoped by [`CloudSnapshot::error_scope`].
    pub error: Option<AppError>,
    /// Typed Cloud surface that produced [`CloudSnapshot::error`].
    #[serde(default)]
    pub error_scope: Option<CloudErrorScope>,
}

/// One confirmed Host prompt awaiting the user's pairing decision.
///
/// `display_name` and `os_family` are the advisory pre-pair directory preview.
/// They are display-only and default to empty when Access cannot answer.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppPairingPrompt {
    pub host_id: String,
    pub access_url: String,
    /// Normalized lowercase hex fingerprint Core verified in the handshake.
    pub fingerprint: String,
    pub fingerprint_display: String,
    pub display_name: String,
    pub os_family: String,
    /// Unix time in milliseconds after which the prompt is rejected.
    pub expires_at_unix_ms: i64,
}

/// Terminal result of the last Standalone pairing attempt.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppPairingOutcome {
    /// Confirmed Host on success.
    pub host_id: Option<String>,
    /// Stable failure code; `None` on success.
    ///
    /// Retained for compatibility with clients that still classify the legacy
    /// token; new shells render [`AppPairingOutcome::failure`] instead.
    pub code: Option<String>,
    /// Typed failure classification; `None` on success.
    ///
    /// A projection may carry a legacy `code` from a Core path that predates
    /// the typed enum, so shells treat a missing `failure` as "unclassified".
    #[serde(default)]
    pub failure: Option<PairingFailure>,
}

/// Typed terminal failure of a Standalone pairing attempt.
///
/// This is the single vocabulary every shell renders. A dispatch error is not a
/// pairing failure (the shell must fix its request); terminal attempt outcomes
/// arrive as a [`PairingSnapshot::outcome`] carrying one of these variants.
#[derive(Debug, Clone, Copy, PartialEq, Eq, Hash, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum PairingFailure {
    /// The submitted invitation was empty after trimming.
    Empty,
    /// The invitation was not a URL, or its pairing route was malformed.
    Malformed,
    /// The invitation used a scheme other than `whalerein`, `https` or `http`.
    UnsupportedScheme,
    /// The `access` parameter was missing, empty or not an HTTP(S) origin.
    InvalidAccessUrl,
    /// The invitation carried no token.
    MissingToken,
    /// The invitation, or its prompt window, expired before it was answered.
    Expired,
    /// The attempt produced no prompt or decision inside its documented window.
    Timeout,
    /// The user rejected the prompt or aborted the attempt.
    Cancelled,
    /// The confirmed Host fingerprint did not match the pinned or expected one.
    FingerprintMismatch,
    /// The submitted invitation failed local input validation.
    InvalidInput,
    /// The Host was not reachable.
    HostOffline,
    /// The device grant was revoked, or the pairing was fenced by a revocation.
    Revoked,
    /// The Host speaks an incompatible protocol version.
    ProtocolVersionIncompatible,
    /// Two authoritative pairing facts conflicted (for example a stale route).
    Conflict,
    /// A dependency the attempt needs was temporarily unavailable.
    Unavailable,
    /// The attempt needs a committed pairing this client does not have.
    NotPaired,
    /// An internal invariant or unclassified failure ended the attempt.
    Internal,
}

impl PairingFailure {
    /// Stable legacy token for this failure.
    ///
    /// The string mirrors the Core/ErrorCode vocabulary where one exists so the
    /// retained [`AppPairingOutcome::code`] stays comparable across clients.
    pub fn as_str(self) -> &'static str {
        match self {
            Self::Empty => "invitation_empty",
            Self::Malformed => "invitation_malformed",
            Self::UnsupportedScheme => "invitation_unsupported_scheme",
            Self::InvalidAccessUrl => "invitation_invalid_access_url",
            Self::MissingToken => "invitation_missing_token",
            Self::Expired => "invitation_expired",
            Self::Timeout => "timeout",
            Self::Cancelled => "cancelled",
            Self::FingerprintMismatch => "host_fingerprint_mismatch",
            Self::InvalidInput => "invalid_argument",
            Self::HostOffline => "host_offline",
            Self::Revoked => "revoked",
            Self::ProtocolVersionIncompatible => "protocol_version_incompatible",
            Self::Conflict => "conflict",
            Self::Unavailable => "unavailable",
            Self::NotPaired => "not_paired",
            Self::Internal => "internal",
        }
    }

    /// Classify one stable failure token, total over the legacy vocabulary.
    ///
    /// The mapping matches the classification the iOS shell used to apply to
    /// `AppPairingOutcome.code`, so a client can reinterpret an older projection
    /// without a second policy table. Unknown tokens are `Internal`.
    pub fn from_wire(code: &str) -> Self {
        match code {
            "invitation_empty" => Self::Empty,
            "invitation_malformed" | "invitation_invalid" => Self::Malformed,
            "invitation_unsupported_scheme" => Self::UnsupportedScheme,
            "invitation_invalid_access_url" => Self::InvalidAccessUrl,
            "invitation_missing_token" => Self::MissingToken,
            "invitation_expired" | "expired" => Self::Expired,
            "timeout" => Self::Timeout,
            "cancelled" | "pairing_fenced" => Self::Cancelled,
            "host_fingerprint_mismatch" | "security_error" => Self::FingerprintMismatch,
            "invalid_argument"
            | "invalid_input"
            | "invalid_configuration"
            | "invalid_url"
            | "invalid_syntax"
            | "invalid_tls"
            | "invalid_mode"
            | "invalid_mode_fields"
            | "server_mismatch"
            | "insecure_downgrade"
            | "not_open" => Self::InvalidInput,
            "host_offline" | "observation_interrupted" | "channel_mismatch" => Self::HostOffline,
            "revoked" | "authority_closed" => Self::Revoked,
            "protocol_version_incompatible" => Self::ProtocolVersionIncompatible,
            "conflict" | "payload_digest_mismatch" => Self::Conflict,
            "unavailable"
            | "pairing_committed_unavailable"
            | "pairing_committed_unconfirmed"
            | "instance_unavailable"
            | "cache_error"
            | "rate_limited"
            | "quota_exhausted"
            | "device_quota_exceeded"
            | "removal_review_required"
            | "tls_untrusted"
            | "local_network_denied" => Self::Unavailable,
            "not_paired" => Self::NotPaired,
            _ => Self::Internal,
        }
    }

    /// Classify one [`ErrorCode`], total over the shared error vocabulary.
    ///
    /// Codes that carry a finer legacy distinction (fingerprint mismatch, TLS
    /// trust) are classified by [`PairingFailure::from_wire`] where the caller
    /// still has the stable Core token; this mapping is the fallback for a
    /// typed boundary that only exposes [`ErrorCode`].
    pub fn from_error_code(code: ErrorCode) -> Self {
        match code {
            ErrorCode::InvalidInput
            | ErrorCode::NotOpen
            | ErrorCode::UnknownScenario
            | ErrorCode::InsecureDowngrade
            | ErrorCode::ServerMismatch => Self::InvalidInput,
            ErrorCode::NotFound | ErrorCode::Unavailable | ErrorCode::InstanceUnavailable => {
                Self::Unavailable
            }
            ErrorCode::Revoked => Self::Revoked,
            ErrorCode::QuotaExhausted
            | ErrorCode::DeviceQuotaExceeded
            | ErrorCode::RemovalReviewRequired
            | ErrorCode::RateLimited
            | ErrorCode::TlsUntrusted
            | ErrorCode::LocalNetworkDenied => Self::Unavailable,
            ErrorCode::HostOffline | ErrorCode::ChannelMismatch => Self::HostOffline,
            ErrorCode::Timeout | ErrorCode::UnknownResult => Self::Timeout,
            ErrorCode::Conflict | ErrorCode::ApprovalDigestMismatch => Self::Conflict,
            ErrorCode::ProtocolIncompatible => Self::ProtocolVersionIncompatible,
            ErrorCode::Cancelled => Self::Cancelled,
            ErrorCode::NotPaired => Self::NotPaired,
            ErrorCode::PayloadTooLarge => Self::InvalidInput,
            ErrorCode::InvitationExpired => Self::Expired,
            ErrorCode::InvitationInvalid => Self::Malformed,
            ErrorCode::Unauthorized
            | ErrorCode::AuthenticationRequired
            | ErrorCode::AuthorizationExpired
            | ErrorCode::HostRejected
            | ErrorCode::Unsupported
            | ErrorCode::SelectionRequired
            | ErrorCode::Internal
            | ErrorCode::StaleCatalog
            | ErrorCode::Other => Self::Internal,
        }
    }
}

/// Pairing section of the shell projection.
///
/// Like Cloud, pairing is a section of the shell rather than a seventh store:
/// the pending prompt carries its decision deadline and the last terminal
/// outcome, so a shell renders the sheet without re-deriving attempt state.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct PairingSnapshot {
    /// An attempt is in flight, including while a prompt waits for a decision.
    pub loading: bool,
    /// Confirmed Host prompt awaiting approval or rejection.
    pub prompt: Option<AppPairingPrompt>,
    /// Terminal result of the last attempt.
    pub outcome: Option<AppPairingOutcome>,
}

/// One authorized Host row.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct HostRow {
    pub host_id: String,
    pub display_name: String,
    /// Hybrid peer fingerprint confirmed during pairing. Empty when the Host
    /// has not been pinned yet.
    #[serde(default)]
    pub fingerprint: String,
    /// Standalone Access origin this Host is bound through, canonicalized.
    /// `None` for Cloud rows: a Cloud route is not a self-hosted origin.
    #[serde(default, skip_serializing_if = "Option::is_none")]
    pub access_origin: Option<String>,
    pub online: bool,
    pub protocol_version: u32,
    pub agent_count: u32,
    pub summary_stale: bool,
    /// Authoritative device connection state. `None` means the connection was
    /// never opened, which is different from a terminal `offline` snapshot.
    pub connection_state: Option<String>,
    /// Typed projection of [`Self::connection_state`]; `NeverOpened` replaces
    /// the old `None`.
    #[serde(default)]
    pub connection: HostConnectionState,
    /// Terminal failure code, when Core reported one.
    pub connection_code: Option<String>,
    /// Whether the Host connection reported a terminal authority-loss failure
    /// (session revocation, Host/grant removal, or device revocation). Shells
    /// read this directly instead of parsing `connection_code` strings.
    #[serde(default)]
    pub authority_lost: bool,
    /// When the connection entered its current state.
    pub connection_since_unix_ms: u64,
    /// Whether this Host is paired locally on this device (survives Cloud
    /// account transitions).
    #[serde(default)]
    pub paired_locally: bool,
    /// Whether this Host came from the signed-in Cloud account's directory
    /// (cleared on Cloud account change or sign-out).
    #[serde(default)]
    pub in_cloud_directory: bool,
}

/// Last conversation Core restored for this instance.
///
/// This is durable client routing state, not a shell preference: Core writes it
/// after a conversation opens and clears it with the identity it belongs to.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct LastSessionRef {
    pub host_id: String,
    pub session_id: String,
    pub title: String,
}

/// One actionable recovery signal rendered in the shell banner.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[serde(rename_all = "snake_case")]
#[cfg_attr(feature = "ffi", derive(uniffi::Enum))]
pub enum RecoverySignal {
    /// Journaled commands still need a reconciled outcome.
    PendingCommands { count: u32 },
    /// The local cache was rebuilt from scratch.
    CacheRebuild { reason: String },
    /// Authorization verification did not complete.
    AuthorizationVerificationPending,
    /// Revocation cleanup needs operator inspection.
    RevocationInspection,
    /// Revoked-identity retention could not be verified.
    RevokedRetentionUnverified,
}

/// Shell snapshot: auth, Hosts, active Host and recovery banner.
#[derive(Debug, Clone, PartialEq, Eq, Default, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct ShellSnapshot {
    pub revision: u64,
    /// Remote push and Live Activity registration projection.
    #[serde(default)]
    pub push: PushSnapshot,
    pub auth: AuthState,
    /// Core-owned access lifecycle state (`None`, `Revoked`, or upgrade).
    #[serde(default)]
    pub access: AccessState,
    pub hosts: Vec<HostRow>,
    pub active_host: Option<String>,
    /// Host persisted by Core as this instance's default.
    pub default_host: Option<String>,
    /// Reason `default_host` was cleared automatically (for example
    /// `"account_changed"` when the previous default belonged to another Cloud
    /// account). Cleared once a default Host is loaded or selected.
    #[serde(default)]
    pub default_host_reset_reason: Option<String>,
    /// Last conversation Core restored for this instance.
    pub last_session: Option<LastSessionRef>,
    /// Core-owned business landing state for the shell root.
    ///
    /// Shells derive their root surface from this value instead of re-deriving
    /// it from `auth`, `access`, `hosts` and the session list.
    #[serde(default)]
    pub landing: ShellLandingState,
    pub loading: bool,
    pub error: Option<AppError>,
    pub recovery: Vec<RecoverySignal>,
    /// Core service label (`whalerein_cloud` or `standalone`).
    pub service: String,
    /// Typed projection of [`Self::service`].
    #[serde(default)]
    pub service_kind: InstanceServiceKind,
    pub config_path: String,
    pub data_dir: String,
    pub testing_environment: Option<String>,
    pub instance_id: Option<String>,
    /// Core account state name.
    pub account_state: String,
    /// Typed projection of [`Self::account_state`].
    #[serde(default)]
    pub account_phase: InstanceAccountState,
    pub remote_signout_pending: bool,
    /// Core device access name.
    pub device_access: String,
    /// Typed projection of [`Self::device_access`].
    #[serde(default)]
    pub device_access_state: InstanceDeviceAccess,
    /// Result of the last explicit Cloud Host revocation.
    pub last_revocation_state: Option<String>,
    /// Cloud account, sign-in attempt, app sessions and directory.
    pub cloud: CloudSnapshot,
    /// Pending Standalone pairing prompt and the last terminal result.
    pub pairing: PairingSnapshot,
    /// Ambiguous send operations listed from the local journal.
    pub retained_operations: Vec<AppRetainedOperation>,
    /// Durable control commands and an unconsumed Standalone pairing FINISH.
    pub pending_operations: Vec<AppRetainedOperation>,
    /// Cached transcript evidence for the last cold-launch probe.
    pub cached_message: Option<AppCachedMessageEvidence>,
    /// Result of the last exact history read from Settings.
    pub last_read_message: Option<AppMessageRead>,
    /// Pending discrete reminders, oldest first.
    ///
    /// Core raises one event per phase transition and keeps it until a shell
    /// acknowledges it through `AppAction::AckSessionAlert`, so replaying a
    /// snapshot never raises the same reminder twice. Bounded to 32 entries.
    #[serde(default)]
    pub session_alerts: Vec<super::SessionAlertEvent>,
    /// Single focused session activity projected across the whole shell.
    ///
    /// Unlike `ConversationSnapshot.activity`, this projection survives closing
    /// the conversation and continues tracking the active session from the
    /// session list until it reaches a terminal phase, another active session
    /// takes focus, or the owning Host/identity is cleared.
    #[serde(default)]
    pub active_activity: Option<super::ActivityProjection>,
}

/// One journaled operation projected for recovery.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppRetainedOperation {
    pub operation_id: String,
    /// `send`, `control` or `pairing`.
    pub kind: String,
    /// Typed projection of [`Self::kind`].
    #[serde(default)]
    pub operation_kind: RetainedOperationKind,
    pub host_id: Option<String>,
    pub session_id: Option<String>,
    /// Shared recovery status vocabulary.
    pub status: String,
    /// The command receipt, when the journal holds one.
    pub receipt: Option<AppCommandView>,
    /// Proof-backed reply outcome after an explicit retained-send recovery.
    pub reply: Option<AppSendReply>,
    /// Canonical reply content after an explicit read.
    pub content: Option<TimelineItem>,
    /// Stable read-failure code kept separate from the confirmation.
    pub read_error: Option<AppError>,
}

// ---------------------------------------------------------------------------
// Diagnostics
// ---------------------------------------------------------------------------

/// One Host row inside a diagnostics capture.
///
/// `host_ref` is local-only decoration metadata and is never part of the
/// exported document.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct AppDiagnosticsHost {
    pub label: String,
    pub host_ref: String,
    pub connection_state: String,
}

/// One Host row of the structured diagnostics summary.
///
/// Only the anonymous capture label and its in-process connection state cross
/// the boundary; the local-only `host_ref` stays out of the summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DiagnosticsSummaryHost {
    pub label: String,
    pub connection_state: String,
}

/// The most recent retained failure as the structured summary reports it.
///
/// `code` is the authoritative stable code; `layer` and `stage` are the ones
/// the capture retained for that event. Nothing is inferred from the code text.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DiagnosticsFailureFactView {
    pub code: String,
    pub layer: Option<String>,
    pub stage: Option<String>,
}

/// Structured projection of one captured diagnostics document.
///
/// AppState builds this exactly once from the same allowlisted capture facts
/// that produced [`DiagnosticsSnapshot::document_text`], so shells never parse
/// Core's document. It is present only while a capture is retained: an empty
/// store (no capture yet, or after an explicit clear) projects `None`. The
/// legacy text fields remain until the Contract phase retires them.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DiagnosticsSummaryView {
    pub schema: Option<String>,
    pub captured_at_unix_ms: Option<i64>,
    pub core_version: Option<String>,
    pub protocol_version: Option<u32>,
    /// Paired Access address carried by the captured report, when known.
    pub address: Option<String>,
    /// Capture Host rows in captured order.
    pub hosts: Vec<DiagnosticsSummaryHost>,
    /// Absent when the capture retained no failure.
    pub last_failure: Option<DiagnosticsFailureFactView>,
    pub redaction_fields: Vec<String>,
    pub field_names: Vec<String>,
}

/// One redacted diagnostic summary.
#[derive(Debug, Clone, PartialEq, Eq, Serialize, Deserialize)]
#[cfg_attr(feature = "ffi", derive(uniffi::Record))]
pub struct DiagnosticsSnapshot {
    pub revision: u64,
    pub loading: bool,
    pub error: Option<AppError>,
    pub capture_id: Option<String>,
    pub captured_at_unix_ms: Option<i64>,
    pub summary: Option<String>,
    /// Stable code of the most recent retained local failure.
    pub last_failure_code: Option<String>,
    pub host_labels: Vec<String>,
    /// Anonymous labels plus local-only Host references from the capture.
    pub hosts: Vec<AppDiagnosticsHost>,
    pub redacted_fields: Vec<String>,
    /// Structured summary of the retained capture; `None` until one exists.
    #[serde(default)]
    pub structured: Option<DiagnosticsSummaryView>,
    /// Exact UTF-8 document preview/save consumers render.
    pub document_text: String,
    /// Authoritative report bytes.
    pub document: Vec<u8>,
    pub document_bytes: u64,
    pub export_path: Option<String>,
    pub exported_bytes: Option<u64>,
}
