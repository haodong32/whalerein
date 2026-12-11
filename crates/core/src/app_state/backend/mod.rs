//! Backend boundary between the projection layer and Core.
//!
//! `CoreBackend` is the only capability the stores may rely on. The live
//! implementation wraps [`crate::api::Core`]; deterministic scenarios
//! implement the same trait with scripted values, so every state transition is
//! testable without a Host or a simulator.

use std::future::Future;
use std::pin::Pin;

use crate::api::{
    Cancellation, CommandHandle, ConnectionSnapshot, CoreResult, CreateSessionInput, DeliveryMode,
    DiagnosticsSnapshot, DownloadOutcome, DownloadProgress, ExportManifest, ForkOutcome, HostInfo,
    ModelCatalog, ObservationInterests, PendingQueue, PendingQueueAction, QuestionAnswer,
    QuestionBatchInfo, SendReply, SessionCapabilities, SessionEvent, SessionKey, SessionList,
    SessionModel, SessionSummary, SourceInstance,
};
use tokio::sync::mpsc;

use crate::conversation::ConversationMessage;
use crate::history::HistoryPage;

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    CloudAccountProfile, CloudAccountSessionInfo, CloudAuthAttemptInfo, CloudConnectOutcome,
    CloudDirectoryHostEntry, CloudSnapshot, LastSessionRef, RecoverySignal,
};

mod live;

pub use live::{live_backend, LiveCoreBackend};

/// Boxed future used by the object-safe backend trait.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// One authorized Host plus the shell-level recovery and instance facts.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct ShellStatus {
    pub paired: bool,
    pub signed_in: bool,
    pub hosts: Vec<HostInfo>,
    pub recovery: Vec<RecoverySignal>,
    /// Persisted default Host.
    pub default_host: Option<String>,
    /// Last conversation Core persisted for cold-launch routing.
    pub last_session: Option<LastSessionRef>,
    /// Current device connection per Host.
    pub connections: Vec<ConnectionSnapshot>,
    pub service: String,
    pub config_path: String,
    pub data_dir: String,
    pub testing_environment: Option<String>,
    pub instance_id: Option<String>,
    pub account_state: String,
    pub remote_signout_pending: bool,
    pub device_access: String,
    /// Cloud account and sign-out state read with the shell.
    pub cloud: CloudSnapshot,
}

/// One live Host-connection stream owned by the app-state controller.
pub struct HostMonitorSubscription {
    pub changes: mpsc::Receiver<ConnectionSnapshot>,
}

impl std::fmt::Debug for HostMonitorSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("HostMonitorSubscription(..)")
    }
}

/// One live observation stream for an open conversation.
pub struct SessionSubscription {
    pub events: mpsc::Receiver<SessionEvent>,
}

impl std::fmt::Debug for SessionSubscription {
    fn fmt(&self, formatter: &mut std::fmt::Formatter<'_>) -> std::fmt::Result {
        formatter.write_str("SessionSubscription(..)")
    }
}

/// One recovered send plus the exact reply content, when it could be read.
///
/// `receipt` proves the Host settled the original operation. `message` is the
/// canonical reply inserted into the timeline; `read_error` keeps the
/// confirmation while recording that only the content read failed.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct SendFollowResult {
    /// Original operation identity.
    pub operation_id: String,
    /// Original Host and Session target.
    pub session: SessionKey,
    /// Proof-backed reply outcome, when a follow-up ran.
    pub reply: Option<SendReply>,
    pub receipt: Option<CommandHandle>,
    pub message: Option<ConversationMessage>,
    pub read_error: Option<AppError>,
}

/// One attachment download request.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentRequest {
    pub key: SessionKey,
    pub reference: String,
    pub destination: String,
    pub file_name: Option<String>,
    pub overwrite: bool,
}

/// Display metadata for one committed attachment occurrence.
///
/// Bytes are never fetched; the descriptor only describes a reference the
/// Source already reported. Scoping and availability rules stay in Core.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct AttachmentDescriptor {
    pub name: String,
    pub media_type: String,
    pub size: u64,
    pub available: bool,
}

/// One journaled operation the shell can list and recover.
///
/// `kind` is one of `send`, `control` or `pairing`; `status` is the shared
/// recovery vocabulary (`submitted`, `accepted`, `uncertain`, `failed`,
/// `confirmed`). A control or pairing operation has no session scope.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct RetainedOperation {
    pub operation_id: String,
    pub kind: String,
    pub host_id: Option<String>,
    pub session_id: Option<String>,
    pub status: String,
    pub receipt: Option<CommandHandle>,
}

/// The two journal lists the shell projects for recovery.
///
/// `retained` holds ambiguous sends; `pending` holds durable control commands
/// and an unconsumed Standalone pairing FINISH. Both are local state: listing
/// never performs a status lookup and never resumes pairing.
#[derive(Debug, Clone, PartialEq, Eq, Default)]
pub struct RetainedOperations {
    pub retained: Vec<RetainedOperation>,
    pub pending: Vec<RetainedOperation>,
}

/// Every Core operation the projection layer is allowed to call.
///
/// Methods are intentionally coarse: one user intent maps to at most a few
/// calls, so a scenario only scripts the operations a journey actually uses.
pub trait CoreBackend: Send + Sync + 'static {
    fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>>;
    fn connect_host(&self, host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>>;
    fn disconnect_host(&self, host_id: &str);
    /// Start the app-level Host probe and stream its transitions.
    ///
    /// The default keeps read-only and scenario backends source-compatible; it
    /// yields no snapshots and closes immediately.
    fn start_host_monitor(
        &self,
        _host_ids: Vec<String>,
    ) -> BoxFuture<'_, CoreResult<HostMonitorSubscription>> {
        Box::pin(async {
            let (_sender, changes) = mpsc::channel(1);
            Ok(HostMonitorSubscription { changes })
        })
    }
    /// Stop the probe and its Host connections.
    fn stop_host_monitor(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn load_sessions(&self, host_id: &str) -> BoxFuture<'_, CoreResult<SessionList>>;
    fn load_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>>;
    fn load_model_catalog(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>>;
    /// Read one Host-qualified session summary for the management screen.
    fn load_session_details(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionSummary>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Every visible Agent for one Host, including Agents that cannot create.
    fn load_session_agents(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Agents eligible for session creation on one Host.
    fn load_session_create_agents(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Vec<SourceInstance>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Whether the Host advertises native session creation.
    fn session_create_supported(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<bool>> {
        Box::pin(async { Ok(false) })
    }
    /// Model catalog for the Agent that owns one Host, not a session.
    fn load_host_model_catalog(
        &self,
        _host_id: &str,
        _instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Model catalog for the Agent that owns one session.
    fn load_session_model_catalog(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
        self.load_model_catalog(key)
    }
    fn read_session_model(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>>;
    fn select_session_model(
        &self,
        key: &SessionKey,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn create_session(
        &self,
        host_id: &str,
        input: CreateSessionInput,
        instance_id: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn fork_session(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>>;
    fn load_history(
        &self,
        key: &SessionKey,
        continuation: Option<String>,
    ) -> BoxFuture<'_, CoreResult<HistoryPage>>;
    /// Read the Host-scoped cached transcript without a network call.
    ///
    /// `None` means the backend has no cache (deterministic scenarios); the
    /// controller then reports a typed `not_found` instead of inventing rows.
    fn load_cached_history(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<Vec<ConversationMessage>>>> {
        Box::pin(async { Ok(None) })
    }
    /// Re-read one ambiguous send by its original operation identity and follow
    /// its exact reply content.
    ///
    /// The default keeps read-only and scenario backends source-compatible.
    fn recover_send(
        &self,
        _key: &SessionKey,
        _operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        Box::pin(async { Ok(None) })
    }
    /// Recover one retained send without an open conversation.
    ///
    /// The default keeps read-only and scenario backends source-compatible.
    fn recover_retained_send(
        &self,
        _operation_id: &str,
        _follow: bool,
    ) -> BoxFuture<'_, CoreResult<Option<SendFollowResult>>> {
        Box::pin(async { Ok(None) })
    }
    /// Read one exact committed message through Core history.
    ///
    /// The default keeps read-only and scenario backends source-compatible.
    fn read_history_message(
        &self,
        _reference: &crate::history::MessageReference,
    ) -> BoxFuture<'_, CoreResult<ConversationMessage>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Number of committed messages held in the local transcript cache.
    ///
    /// Local-only: this never opens a channel.
    fn load_cached_message_count(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<u32>> {
        Box::pin(async { Ok(0) })
    }
    fn send_message(
        &self,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    /// Re-read one command receipt after an uncertain send. The default keeps
    /// read-only and test backends source-compatible.
    fn refresh_command(
        &self,
        _key: &SessionKey,
        _command_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<CommandHandle>>> {
        Box::pin(async { Ok(None) })
    }
    fn load_queue(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>>;
    fn mutate_queue(
        &self,
        key: &SessionKey,
        item_id: &str,
        action: PendingQueueAction,
        text: &str,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn interrupt(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn wait_for_quiescence(
        &self,
        key: &SessionKey,
        timeout_ms: u64,
    ) -> BoxFuture<'_, CoreResult<crate::api::WaitObservation>>;
    fn resolve_approval(
        &self,
        host_id: &str,
        approval_id: &str,
        approve: bool,
        digest: &[u8],
        version: i64,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn answer_questions(
        &self,
        key: &SessionKey,
        batch: &QuestionBatchInfo,
        answers: Vec<QuestionAnswer>,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>>;
    fn observe(
        &self,
        key: &SessionKey,
        interests: ObservationInterests,
    ) -> BoxFuture<'_, CoreResult<SessionSubscription>>;

    /// Read the persisted composer draft for one Host-qualified session.
    fn load_draft(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<Option<String>>> {
        Box::pin(async { Ok(None) })
    }
    /// Persist one composer draft. Empty text clears it.
    fn save_draft(&self, _key: &SessionKey, _text: &str) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Clear one composer draft.
    fn clear_draft(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Forget the local device identity and pairing material.
    fn forget_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Forget the local identity while leaving remote grants intact.
    fn forget_local_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Revoke this device's grants while keeping the profile identity.
    fn revoke_device(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Revoke one Cloud Host grant and report its resulting state.
    fn revoke_cloud_host(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Ok("revoked".to_owned()) })
    }

    /// Pair one Standalone Host from an invitation.
    ///
    /// `prompt` receives the confirmed Host once the Noise handshake reaches
    /// the user decision; `decision` answers it. Dropping the decision receiver
    /// rejects the prompt. The controller runs this future off the dispatch
    /// path and feeds the decision from `PairingDecide`, so the synchronous
    /// Core callback never blocks the caller.
    ///
    /// The default keeps read-only backends source-compatible.
    fn pair_standalone(
        &self,
        _invitation: &str,
        _prompt: mpsc::UnboundedSender<crate::api::PairingPrompt>,
        _decision: mpsc::UnboundedReceiver<crate::api::PairingDecision>,
    ) -> BoxFuture<'_, CoreResult<crate::api::PairingOutcome>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// Begin the native iOS authorization-code flow.
    fn cloud_auth_start(&self) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Begin the Android authorization-code flow for one environment.
    fn cloud_auth_start_android(
        &self,
        _environment: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAuthAttemptInfo>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Recover a lost exchange from the pending attempt credential.
    fn cloud_auth_recover(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Complete the pending attempt from its callback URL.
    fn cloud_auth_complete(
        &self,
        _callback_url: &str,
    ) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Drop the pending attempt.
    fn cloud_auth_cancel(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Verify the retained account session against Cloud.
    fn refresh_cloud_account(&self) -> BoxFuture<'_, CoreResult<CloudAccountProfile>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// End this Cloud app session; `false` means remote sign-out is pending.
    fn cloud_sign_out(&self) -> BoxFuture<'_, CoreResult<bool>> {
        Box::pin(async { Ok(true) })
    }
    /// Account app sessions.
    fn cloud_account_sessions(&self) -> BoxFuture<'_, CoreResult<Vec<CloudAccountSessionInfo>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Revoke one account app session and report its resulting state.
    fn cloud_revoke_session(&self, _session_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    /// Revoke every account app session and report its resulting state.
    fn cloud_revoke_all_sessions(&self) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    /// The account's Cloud computer directory.
    fn cloud_directory(&self) -> BoxFuture<'_, CoreResult<Vec<CloudDirectoryHostEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Connect one explicitly selected eligible Cloud computer.
    fn connect_cloud(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<CloudConnectOutcome>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Persist one authorized Host as this instance's default.
    fn select_default_host(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Persist the last opened conversation for cold-launch routing.
    fn set_last_session(&self, _session: LastSessionRef) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Clear the last opened conversation with the identity it belongs to.
    fn clear_last_session(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>>;
    /// Take a fresh capture, replacing the retained document.
    fn refresh_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
        self.load_diagnostics()
    }
    fn export_diagnostics(&self, path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>>;
    /// Clear Core's bounded diagnostic journal for this instance.
    fn clear_diagnostics(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    fn download_attachment(
        &self,
        request: AttachmentRequest,
        progress: mpsc::UnboundedSender<DownloadProgress>,
        cancellation: Cancellation,
    ) -> BoxFuture<'_, CoreResult<DownloadOutcome>>;

    /// Read display metadata for one committed attachment occurrence.
    ///
    /// The default keeps read-only and scenario backends source-compatible.
    fn describe_attachment(
        &self,
        _key: &SessionKey,
        _reference: &str,
    ) -> BoxFuture<'_, CoreResult<AttachmentDescriptor>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// List every retained send and pending control/pairing operation.
    ///
    /// Local journal only: no status lookup and no pairing attempt. The
    /// default keeps read-only backends source-compatible.
    fn load_retained_operations(&self) -> BoxFuture<'_, CoreResult<RetainedOperations>> {
        Box::pin(async { Ok(RetainedOperations::default()) })
    }

    /// Recover one retained control command or Standalone pairing operation
    /// under its original identity without submitting anything new.
    fn recover_pending_command(
        &self,
        _operation_id: &str,
    ) -> BoxFuture<'_, CoreResult<RetainedOperation>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
}
