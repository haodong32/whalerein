//! Public Core API.
//!
//! CLI and future bindings call only this module. HTTP DTOs, WebSocket topics and
//! Noise messages stay behind it.
//!
//! Apps open an instance with [`Core::open`] and submit sends through
//! [`Core::submit_message_operation`]. Previous client entry points are
//! rejected by the public API.
//!
//! ```compile_fail,E0432
//! use whalerein_core::CoreOptions;
//! ```
//!
//! ```compile_fail,E0432
//! use whalerein_core::Profiles;
//! ```
//!
//! ```compile_fail,E0599
//! use whalerein_core::api::{Core, SessionKey};
//! fn submit(core: &Core, target: &SessionKey) {
//!     let _ = core.send_message(target, "fixture");
//! }
//! ```
//!
//! ```compile_fail,E0599
//! use whalerein_core::api::Core;
//! fn recover(core: &Core) {
//!     let _ = core.resume_pairing();
//! }
//! ```

pub(crate) mod config;
pub(crate) mod core;
mod error;
mod image_input;
pub(crate) mod instance;
mod proto_compat;
#[cfg(any(test, feature = "test-support"))]
pub mod test_support;
mod types;

pub use crate::access::transport::{
    resolve_transport_settings, TransportBudget, TransportOverrides, TransportProfile,
    TransportSettings,
};
pub use crate::account::native::{
    android_redirect_uri, AccountHost, AccountIdentity, AccountLoginPrompt, AccountSessionInfo,
    AccountSessionState, AccountWorkspace, CloudAuthAttempt, CloudAuthPlatform, SignedInAccount,
    ANDROID_REDIRECT_URI,
};
pub use crate::account::Environment;
pub use crate::attachments::{
    AttachmentLimits, AttachmentReference, DownloadOutcome, DownloadProgress, DownloadRequest,
};
pub use crate::connection::ConnectionSnapshot;
pub use crate::diagnostics::journal::{
    DiagnosticContext, DiagnosticEvent, DiagnosticKind, DiagnosticLevel, DiagnosticSink,
};
pub use crate::diagnostics::MetricSample;
#[cfg(any(test, feature = "bench"))]
pub use crate::observation::bench;
pub use crate::observation::SessionObservation;
pub use crate::pairing::{PairingDecision, PairingError};
pub use crate::route::{HostRoute, RecoveryDecision, RouteStatus};
pub use crate::runtime::ConnectionState;
#[cfg(unix)]
pub use crate::security::FileSecretStore;
#[cfg(feature = "keyring")]
pub use crate::security::KeyringSecretStore;
pub use crate::security::{MemorySecretStore, SecretError, SecretStore};
pub use crate::session::SessionKey;
#[cfg(test)]
pub use config::default_data_dir;
pub(crate) use core::attachment_cache::attachment_cache_file_name;
pub use core::attachment_cache::{AttachmentCacheWrite, CachedAttachmentRecord};
pub use core::cloud_pairing::{
    CloudClientDevice, CloudClientDirectory, CloudRevocationOutcome, CloudRevocationState,
};
#[cfg(test)]
pub use core::CoreOptions;
pub use core::{
    AccountState, ClientStatus, Core, DeviceAccess, ForkOutcome, SendFollowUp, SendOperation,
    SendReply,
};
pub use error::{
    classify_error_code, error_code_action, error_code_exit_code, error_code_name, CoreError,
    CoreResult, ErrorCodeInfo,
};
pub use image_input::{load_message_images, MessageImage};
pub use instance::{ClientConfig, ClientService};
pub use proto_compat::{
    decode_json, protocol_incompatible, require_payload, require_protocol_version, wire_error,
};
pub use types::matches_session_query;
pub use types::{
    is_image_media_type, ApprovalInfo, Cancellation, CommandDiagnostics, CommandHandle,
    ComposerCommandInfo, ComposerCommandKind, CreateSessionInput, DiagnosticExportMode,
    DiagnosticExportTarget, DiagnosticsHost, DiagnosticsSnapshot, DirectoryPage, DoctorReport,
    ExportManifest, HistoryContinuity, HistorySnapshot, HostCapabilities, HostInfo, InputKind,
    InvitationPreflight, LifecycleReceipt, LiveActivityRegistrationInput, ModelCatalog,
    ModelChoice, ModelEffort, ModelEntry, ModelProvider, ModelProviderFailure,
    ModelSelectionReceipt, ObservationInterests, OnlineStatus, OutgoingAttachment,
    OutgoingMessageAttachments, OutgoingRemoteRef, PairingHistoryRecord, PairingOutcome,
    PairingPrompt, PendingCommand, PendingQueue, PendingQueueAction, PendingQueueBlock,
    PendingQueueItem, PushEnvironment, PushLiveActivityProjection, PushPlatform, PushPreferences,
    PushRegistrationInput, PushRegistrationProjection, PushRegistrationStatus, QuestionAnswer,
    QuestionBatchInfo, QuestionFreshness, QuestionItemInfo, QuestionOptionInfo, QuestionPageInfo,
    QuestionReceiptInfo, QuestionStamp, QuestionView, RemoteDirEntry, RemoteEntryKind,
    RemoteFsCapabilities, RevocationOutcome, RevocationRetention, RuntimeBuild, RuntimeChannel,
    RuntimeCloud, RuntimeError, RuntimeSnapshot, RuntimeSource, RuntimeWatch, SessionCapabilities,
    SessionEvent, SessionEventPayload, SessionInventoryRequest, SessionList, SessionListRequest,
    SessionModel, SessionSummary, SourceAvailability, SourceCatalog, SourceInstance, WaitInput,
    WaitObservation, WaitReason, WaitState, WorkspaceSearchPage, WorkspaceSummary,
    MAX_ATTACHMENT_FILES, MAX_ATTACHMENT_IMAGES, MAX_ATTACHMENT_IMAGE_BYTES,
    MAX_ATTACHMENT_IMAGE_TOTAL_BYTES, MAX_INLINE_ATTACHMENT_BYTES,
    MAX_INLINE_ATTACHMENT_TOTAL_BYTES, MAX_RELAY_ATTACHMENT_BYTES, RUNTIME_SNAPSHOT_SCHEMA_VERSION,
    UPLOAD_OBJECT_AAD,
};

// Delivery choices are Core-owned; wire conversion stays internal.
pub use types::{DeliveryMode, QuestionPhase};

/// Existing Host control request lifetime used for bounded cancellation.
pub const CONTROL_REQUEST_TTL_MS: u64 = crate::commands::REQUEST_TTL_MS as u64;
