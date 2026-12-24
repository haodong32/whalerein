//! Shell, Cloud account, pairing, retained-operation, and diagnostics snapshot types.

use serde::{Deserialize, Serialize};

use super::{
    AppCachedMessageEvidence, AppCommandView, AppMessageRead, AppSendReply, CloudClientDeviceState,
    CloudHostAccess, HostConnectionState, InstanceAccountState, InstanceDeviceAccess,
    InstanceServiceKind, RetainedOperationKind, TimelineItem,
};
use crate::app_state::error::AppError;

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
    /// Result of the last explicit Cloud Host revocation.
    pub last_revocation_state: Option<String>,
    /// Last Cloud failure, scoped by [`CloudSnapshot::error_scope`].
    pub error: Option<AppError>,
    /// `auth`, `account`, `signout`, `sessions`, `revoke`, `directory`,
    /// `devices` or `connect`.
    pub error_scope: String,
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
    pub code: Option<String>,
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
    /// Exact UTF-8 document preview/save consumers render.
    pub document_text: String,
    /// Authoritative report bytes.
    pub document: Vec<u8>,
    pub document_bytes: u64,
    pub export_path: Option<String>,
    pub exported_bytes: Option<u64>,
}
