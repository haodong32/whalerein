//! Backend boundary between the projection layer and Core.
//!
//! `CoreBackend` is the only capability the stores may rely on. The live
//! implementation wraps [`crate::api::Core`]; deterministic scenarios
//! implement the same trait with scripted values, so every state transition is
//! testable without a Host or a simulator.

use std::future::Future;
use std::pin::Pin;

use crate::api::{
    Cancellation, ClientService, CommandHandle, ConnectionSnapshot, CoreResult, CreateSessionInput,
    DeliveryMode, DiagnosticsSnapshot, DownloadOutcome, DownloadProgress, ExportManifest,
    ForkOutcome, HostInfo, ModelCatalog, ObservationInterests, PendingQueue, PendingQueueAction,
    QuestionAnswer, QuestionBatchInfo, SendReply, SessionCapabilities, SessionEvent, SessionKey,
    SessionList, SessionListRequest, SessionModel, SessionSummary, SourceInstance,
};
// Remote filesystem and composer catalog types are Core domain values owned by
// the API layer; re-export them so the projection layer imports one place.
pub use crate::api::{
    ComposerCommandInfo, ComposerCommandKind, DirectoryPage, RemoteDirEntry, RemoteFsCapabilities,
    WorkspaceSearchPage,
};
use tokio::sync::mpsc;

use crate::conversation::ConversationMessage;
use crate::history::HistoryPage;

use crate::app_state::error::AppError;
use crate::app_state::snapshot::{
    AppDraftLocalUpload, AppDraftRemoteRef, CloudAccountProfile, CloudAccountSessionInfo,
    CloudAuthAttemptInfo, CloudClientDeviceInfo, CloudConnectOutcome, CloudDirectoryHostEntry,
    CloudSnapshot, LastSessionRef, PushEnvironment, PushPlatform, PushPreferences, PushSnapshot,
    RecoverySignal, SessionRef,
};

mod live;

pub use live::{live_backend, LiveCoreBackend};

/// Boxed future used by the object-safe backend trait.
pub type BoxFuture<'a, T> = Pin<Box<dyn Future<Output = T> + Send + 'a>>;

/// Result of a cache-first session→Agent lookup.
///
/// The three states are explicit so callers do not infer "no mapping" from a
/// backend that simply has no local session cache. Only `Found` authorizes an
/// attribution; `Absent` is an authoritative local-cache miss (the session may
/// be unmapped or deleted), while `Unsupported` keeps the in-memory memo
/// fallback for read-only, scenario and fake backends.
#[derive(Debug, Clone, PartialEq, Eq)]
pub enum CachedAgentLookup {
    Found(String),
    Absent,
    Unsupported,
}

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
    /// Canonical Standalone Access origin every Host row is bound through.
    /// `None` for a Cloud instance (and for a Standalone instance that is not
    /// paired yet), so a Host row cannot advertise a self-hosted origin Cloud
    /// does not have.
    pub access_origin: Option<String>,
    pub config_path: String,
    pub data_dir: String,
    pub testing_environment: Option<String>,
    pub instance_id: Option<String>,
    pub account_state: String,
    pub remote_signout_pending: bool,
    pub device_access: String,
    /// Cloud account and sign-out state read with the shell.
    pub cloud: CloudSnapshot,
    /// Remote push and Live Activity registration projection.
    pub push: PushSnapshot,
}

/// One desired push registration passed from a shell to Core.
///
/// Deliberately not `Debug`: the value carries device bearer tokens.
pub struct PushRegistrationRequest {
    pub platform: PushPlatform,
    pub bundle_id: String,
    pub environment: PushEnvironment,
    pub device_token: Option<String>,
    pub push_to_start_token: Option<String>,
    pub preferences: PushPreferences,
}

/// One desired focused Live Activity binding (`activity_token: None` unbinds).
pub struct LiveActivityRegistrationRequest {
    pub session: SessionRef,
    pub route_key: String,
    pub activity_token: Option<String>,
    pub started_at_unix_ms: i64,
}

/// Switches for one shell read.
///
/// [`Default`] is today's authoritative shell load: verify the retained Cloud
/// App session against `GET /api/v1/client/me` and probe the regional Host
/// directory. `Default` is implemented by hand rather than derived because the
/// derived all-`false` value would be [`ShellLoadOptions::local_only`], a new
/// behaviour, not the existing one.
///
/// The deduplicated cold start asks for [`ShellLoadOptions::cache_first`]: it
/// still probes the directory once (and the probe result is persisted instead
/// of being read twice) but leaves Cloud App-session verification to
/// `RefreshCloudAccount` and to the `/client/hosts` directory read, which is
/// the authoritative revocation signal for that path.
#[derive(Clone, Copy, Debug)]
pub(crate) struct ShellLoadOptions {
    /// Check the retained Cloud App session against `/api/v1/client/me`.
    pub verify_remote_account: bool,
    /// Probe `/v1/hosts`; `false` projects the locally cached directory.
    pub probe_hosts: bool,
}

impl Default for ShellLoadOptions {
    fn default() -> Self {
        Self::authoritative()
    }
}

impl ShellLoadOptions {
    /// Today's shell load: remote account verification plus a directory probe.
    pub(crate) const fn authoritative() -> Self {
        Self {
            verify_remote_account: true,
            probe_hosts: true,
        }
    }

    /// Deduplicated cold start: one directory probe, no `/client/me` call.
    pub(crate) const fn cache_first() -> Self {
        Self {
            verify_remote_account: false,
            probe_hosts: true,
        }
    }

    /// Purely local projection: no network call at all.
    pub(crate) const fn local_only() -> Self {
        Self {
            verify_remote_account: false,
            probe_hosts: false,
        }
    }
}

/// One live Host-connection stream owned by the app-state controller.
pub struct HostMonitorSubscription {
    pub changes: mpsc::Receiver<ConnectionSnapshot>,
    pub catalog_changes: Option<mpsc::Receiver<(String, u64)>>,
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

/// One verified attachment copy held in Core's own recoverable cache.
///
/// Only digests, a media type, an extension and a local filename cross this
/// boundary; the Host's display name is never persisted.
#[derive(Debug, Clone, PartialEq, Eq)]
pub struct CachedAttachment {
    pub session: SessionKey,
    pub cache_key: String,
    pub media_type: String,
    pub ext: String,
    pub bytes: u64,
    pub sha256: String,
    /// Absolute local path of the verified copy.
    pub local_path: String,
    pub last_accessed_unix_ms: i64,
}

/// Attachment payload retained for one submission.
///
/// Core owns the selected staging files and remote references so a retry or a
/// queued send re-submits the exact same payload without re-picking.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct SendAttachments {
    pub local_uploads: Vec<AppDraftLocalUpload>,
    pub remote_refs: Vec<AppDraftRemoteRef>,
}

impl SendAttachments {
    pub fn is_empty(&self) -> bool {
        self.local_uploads.is_empty() && self.remote_refs.is_empty()
    }
}

/// Persisted composer draft: text plus attachment metadata.
///
/// The document is stored as two encrypted draft rows (text and a metadata
/// sidecar) so auxiliary text-only draft readers keep returning the composer
/// text unchanged.
#[derive(Debug, Clone, Default, PartialEq, Eq, serde::Serialize, serde::Deserialize)]
pub struct DraftDocument {
    #[serde(default)]
    pub text: String,
    #[serde(default)]
    pub remote_refs: Vec<AppDraftRemoteRef>,
    #[serde(default)]
    pub local_uploads: Vec<AppDraftLocalUpload>,
}

impl DraftDocument {
    pub fn is_empty(&self) -> bool {
        self.text.is_empty() && self.remote_refs.is_empty() && self.local_uploads.is_empty()
    }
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
    /// Read one shell projection with explicit network switches.
    ///
    /// The default keeps read-only, scenario and fake backends
    /// source-compatible by delegating to [`CoreBackend::load_shell`], i.e. the
    /// authoritative read.
    ///
    /// `ShellLoadOptions` is crate-internal on purpose: this trait is the
    /// projection layer's Core capability, not an extension point for external
    /// implementors, so the options type stays out of the public API.
    #[allow(private_interfaces)]
    fn load_shell_with(
        &self,
        _options: ShellLoadOptions,
    ) -> BoxFuture<'_, CoreResult<ShellStatus>> {
        self.load_shell()
    }
    /// Project the locally cached Host directory without any network call.
    ///
    /// `None` means the backend has no cache (deterministic scenarios and
    /// read-only fakes); a cache-first caller then keeps its previous list.
    fn cached_hosts(&self) -> BoxFuture<'_, CoreResult<Option<Vec<HostInfo>>>> {
        Box::pin(async { Ok(None) })
    }
    /// Clear one Host's reconnect backoff counter.
    ///
    /// The default keeps read-only and scenario backends source-compatible.
    fn reset_reconnect(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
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
            Ok(HostMonitorSubscription {
                changes,
                catalog_changes: None,
            })
        })
    }
    /// Stop the probe and its Host connections.
    fn stop_host_monitor(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Request exactly one page of the unified session list.
    fn load_session_page(
        &self,
        request: &SessionListRequest,
    ) -> BoxFuture<'_, CoreResult<SessionList>>;
    /// Project the locally cached session rows for one Host without I/O.
    fn cached_sessions(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<Vec<SessionSummary>>> {
        Box::pin(async { Ok(Vec::new()) })
    }
    /// Local persisted `seen_updated_at_unix_ms` watermarks for one Host.
    fn session_seen_marks(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<std::collections::HashMap<String, i64>>> {
        Box::pin(async { Ok(std::collections::HashMap::new()) })
    }
    /// Read the persisted Agent owning one cached session for cache-first
    /// resolution.
    ///
    /// The default `Unsupported` keeps read-only, scenario and fake backends
    /// source-compatible: callers retain their in-memory session→Agent memo.
    fn cached_session_agent(
        &self,
        _host_id: &str,
        _session_id: &str,
    ) -> BoxFuture<'_, CoreResult<CachedAgentLookup>> {
        Box::pin(async { Ok(CachedAgentLookup::Unsupported) })
    }
    /// Persist a monotonic local seen watermark for one session.
    fn mark_session_seen(
        &self,
        _key: &SessionKey,
        _seen_at_unix_ms: i64,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
    /// Read cached session capabilities locally without issuing a Host RPC.
    ///
    /// Default returns `Ok(None)` so fake backends exercise the asynchronous
    /// remote capability refresh path when no local cache is seeded.
    fn cached_session_capabilities(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
        Box::pin(async { Ok(None) })
    }
    fn load_session_capabilities(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>>;

    /// Optional remote filesystem and composer-command capabilities advertised
    /// by the Agent that owns `host_id`.
    ///
    /// The default `Unsupported` keeps read-only and scenario backends
    /// source-compatible: the picker then projects the fallback path.
    fn remote_fs_capabilities(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<RemoteFsCapabilities>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// List one remote Host directory.
    ///
    /// Core always asks for every entry (hidden included, no Host-side filter)
    /// and filters locally so toggling a filter costs no round trip.
    fn list_directory(
        &self,
        _host_id: &str,
        _path: &str,
        _include_hidden: bool,
        _limit: u32,
        _cursor: Option<&str>,
    ) -> BoxFuture<'_, CoreResult<DirectoryPage>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// Search one workspace for files matching a bounded query.
    fn search_workspace_files(
        &self,
        _host_id: &str,
        _root_path: &str,
        _query: &str,
        _limit: u32,
    ) -> BoxFuture<'_, CoreResult<WorkspaceSearchPage>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// Create one directory below `parent_path` and return its canonical path.
    fn create_directory(
        &self,
        _host_id: &str,
        _parent_path: &str,
        _name: &str,
    ) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// Read the owning Agent's `/` command and skill catalog.
    ///
    /// The default empty catalog keeps read-only and scenario backends
    /// source-compatible.
    fn composer_commands(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Vec<ComposerCommandInfo>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    fn load_model_catalog(&self, key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>>;

    fn cached_model_catalog(
        &self,
        _host_id: &str,
        _agent_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<ModelCatalog>>> {
        Box::pin(async { Ok(None) })
    }

    fn save_model_catalog(
        &self,
        _host_id: &str,
        _agent_id: &str,
        _catalog: &ModelCatalog,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Persist a per-Agent model catalog only while the session still maps to
    /// that Agent. The default keeps scenario/read-only backends compatible by
    /// delegating and reporting `true`; the live backend performs the atomic
    /// mapping check in the local cache.
    fn save_model_catalog_for_session(
        &self,
        host_id: &str,
        _session_id: &str,
        agent_id: &str,
        catalog: &ModelCatalog,
    ) -> BoxFuture<'_, CoreResult<bool>> {
        let saved = self.save_model_catalog(host_id, agent_id, catalog);
        Box::pin(async move {
            saved.await?;
            Ok(true)
        })
    }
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
    fn cached_session_model(
        &self,
        _host_id: &str,
        _session_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<SessionModel>>> {
        Box::pin(async { Ok(None) })
    }
    fn save_session_model(
        &self,
        _host_id: &str,
        _session_id: &str,
        _model: &SessionModel,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }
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
    /// Submit a message with a caller-assigned operation identity so uncertain
    /// sends can be recovered by that identity even if submission times out.
    fn send_message_with_operation_id(
        &self,
        _operation_id: &str,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        self.send_message(key, text, delivery)
    }
    /// Submit one message together with the draft attachments Core retained.
    ///
    /// The default keeps read-only and scenario backends source-compatible: a
    /// message without attachments takes the plain send path, while an
    /// attachment payload the backend cannot carry is rejected instead of
    /// being silently dropped.
    fn send_message_with_attachments(
        &self,
        operation_id: &str,
        key: &SessionKey,
        text: &str,
        delivery: DeliveryMode,
        attachments: &SendAttachments,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        if attachments.is_empty() {
            return self.send_message_with_operation_id(operation_id, key, text, delivery);
        }
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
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
    fn cancel_question(
        &self,
        _key: &SessionKey,
        _batch: &QuestionBatchInfo,
    ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn refresh_questions(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<crate::api::QuestionView>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    fn refresh_approvals(
        &self,
        _key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Vec<crate::api::ApprovalInfo>>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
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

    /// Read the persisted composer draft including attachment metadata.
    ///
    /// The default keeps read-only, scenario and fake backends
    /// source-compatible: only the text is persisted by those backends.
    fn load_draft_document(
        &self,
        key: &SessionKey,
    ) -> BoxFuture<'_, CoreResult<Option<DraftDocument>>> {
        let key = key.clone();
        Box::pin(async move {
            Ok(self.load_draft(&key).await?.map(|text| DraftDocument {
                text,
                ..DraftDocument::default()
            }))
        })
    }

    /// Persist the composer draft including attachment metadata.
    ///
    /// The default keeps read-only, scenario and fake backends
    /// source-compatible by persisting the text only.
    fn save_draft_document(
        &self,
        key: &SessionKey,
        document: &DraftDocument,
    ) -> BoxFuture<'_, CoreResult<()>> {
        let key = key.clone();
        let text = document.text.clone();
        Box::pin(async move { self.save_draft(&key, &text).await })
    }

    /// Persist one durable outbox entry. Default is a no-op for read-only and
    /// scenario backends.
    fn save_outbox_entry(
        &self,
        _entry: &crate::app_state::stores::outbox::OutboxEntry,
    ) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Delete one durable outbox entry by `client_id`.
    fn delete_outbox_entry(&self, _client_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
    }

    /// Load all persisted outbox entries in creation order.
    fn load_outbox_entries(
        &self,
    ) -> BoxFuture<'_, CoreResult<Vec<crate::app_state::stores::outbox::OutboxEntry>>> {
        Box::pin(async { Ok(Vec::new()) })
    }

    /// True when a durable `SendRecord` exists on disk for `operation_id`.
    fn has_send_record(&self, _operation_id: &str) -> bool {
        false
    }

    /// Read the remembered create-sheet choice for one Host from the local
    /// cache.
    ///
    /// The default `None` keeps read-only and scenario backends
    /// source-compatible; the live backend reads the instance-scoped SQLite row.
    fn create_preference(
        &self,
        _host_id: &str,
    ) -> BoxFuture<'_, CoreResult<Option<(String, String)>>> {
        Box::pin(async { Ok(None) })
    }

    /// Remember the confirmed create-sheet choice for one Host.
    ///
    /// Recording is part of the confirmed-create transition, never a separate
    /// user action. The default keeps read-only and scenario backends
    /// source-compatible; the live backend persists to the instance cache.
    fn save_create_preference(
        &self,
        _host_id: &str,
        _agent_id: &str,
        _cwd: &str,
    ) -> BoxFuture<'_, CoreResult<()>> {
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

    /// Remove exactly one Standalone Host from this device.
    ///
    /// Clears that Host's pin, grant and Host-scoped cache, promotes a remaining
    /// Host or unpairs the instance when it was the last one. The default keeps
    /// read-only backends source-compatible.
    fn remove_standalone_host(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// Pair one Standalone Host from an invitation.
    ///
    /// `prompt` receives the confirmed Host once the Noise handshake reaches
    /// the user decision; `decision` answers it. Dropping the decision receiver
    /// rejects the prompt. The controller runs this future off the dispatch
    /// path and feeds the decision from `PairingDecide`, so the synchronous
    /// Core callback never blocks the caller.
    ///
    /// The configured instance service comes from [`CoreBackend::service`].
    /// Invitation pairing is Standalone-only, so a Cloud instance rejects the
    /// action before this future is created; the default keeps scenario and
    /// read-only backends source-compatible by modeling Standalone.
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

    /// Preflight one Standalone invitation without network or instance state.
    ///
    /// The projection layer calls this when the user pastes or scans a link so
    /// the confirmation sheet can show the origin, its plaintext/local-network
    /// facts and any bound-origin conflict before any pairing side effect. The
    /// default keeps read-only and scenario backends source-compatible.
    fn pairing_preflight(
        &self,
        _uri: &str,
    ) -> BoxFuture<'_, CoreResult<crate::api::InvitationPreflight>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }

    /// The service authority this instance was configured with.
    ///
    /// The projection layer reads it to enforce instance-mode isolation before
    /// an operation reaches Core. The default keeps scenario and read-only
    /// backends source-compatible: they model the Standalone pairing path.
    fn service(&self) -> ClientService {
        ClientService::Standalone
    }

    /// The opened instance's configured Cloud environment, when it is a Cloud
    /// instance.
    ///
    /// [`AppAction::CloudAuthStartFromInstance`] reads it so the shell never
    /// hard-codes an environment. The default keeps read-only, scenario and
    /// headless backends source-compatible: the action reports `unsupported`
    /// instead of opening an attempt.
    fn cloud_environment(&self) -> Option<String> {
        None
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
    /// Whether durable local Core state holds a pending native auth attempt
    /// that a cold restart must recover before starting a new one.
    ///
    /// Additive default: fake/read-only/scenario backends have no durable
    /// pending attempt, so they keep their previous start behavior.
    fn cloud_auth_has_pending_attempt(&self) -> BoxFuture<'_, CoreResult<bool>> {
        Box::pin(async { Ok(false) })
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
    /// Registered client devices in the signed-in Cloud workspace.
    fn cloud_devices(&self) -> BoxFuture<'_, CoreResult<(Vec<CloudClientDeviceInfo>, u32, u32)>> {
        Box::pin(async { Ok((Vec::new(), 0, 0)) })
    }
    /// Revoke one registered client device in the signed-in Cloud workspace.
    fn revoke_cloud_device(&self, _client_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Ok("revoked".to_owned()) })
    }
    /// Request removal of a computer from the signed-in Cloud workspace.
    fn remove_cloud_host(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<String>> {
        Box::pin(async { Ok("removing".to_owned()) })
    }
    /// Connect one explicitly selected eligible Cloud computer.
    fn connect_cloud(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<CloudConnectOutcome>> {
        Box::pin(async { Err(crate::api::CoreError::Unsupported) })
    }
    /// Persist and sync one desired push registration.
    ///
    /// The default keeps read-only, scenario and fake backends source-compatible:
    /// push registration is a live-Core capability and a no-op without Cloud.
    fn set_push_registration(
        &self,
        _registration: PushRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async { Ok(PushSnapshot::default()) })
    }
    /// Drop the desired registration and sync the removal.
    fn clear_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async { Ok(PushSnapshot::default()) })
    }
    /// Bind or unbind the focused Live Activity.
    fn set_live_activity_registration(
        &self,
        _binding: LiveActivityRegistrationRequest,
    ) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async { Ok(PushSnapshot::default()) })
    }
    /// Retry every pending registration sync leg. Idempotent.
    fn retry_push_registration(&self) -> BoxFuture<'_, CoreResult<PushSnapshot>> {
        Box::pin(async { Ok(PushSnapshot::default()) })
    }
    /// Best-effort remote plus local cleanup before an identity transition.
    fn cleanup_push_registration(&self) -> BoxFuture<'_, CoreResult<()>> {
        Box::pin(async { Ok(()) })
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

    /// Directory Core owns for verified attachment copies, when configured.
    ///
    /// A backend without one degrades to in-memory transfer state: nothing is
    /// persisted and automatic downloads stay disabled.
    fn attachment_cache_dir(&self) -> Option<std::path::PathBuf> {
        None
    }

    /// Verified copies Core currently holds that still exist on disk.
    ///
    /// Missing files are the self-heal case: the backend drops their index rows
    /// before returning, so the shell sees an idle occurrence instead of a
    /// broken local path.
    fn cached_attachments(&self) -> CoreResult<Vec<CachedAttachment>> {
        Ok(Vec::new())
    }

    /// Record one freshly committed copy and enforce the cache budget.
    fn record_cached_attachment(&self, _record: &CachedAttachment) -> CoreResult<()> {
        Ok(())
    }

    /// Mark one cached copy as just used so the LRU honors the current view.
    fn touch_cached_attachment(&self, _key: &SessionKey, _cache_key: &str) -> CoreResult<()> {
        Ok(())
    }

    /// Forget one cached copy after its file disappeared or was rejected.
    fn forget_cached_attachment(&self, _key: &SessionKey, _cache_key: &str) -> CoreResult<()> {
        Ok(())
    }

    /// Drop every cached copy for Hosts that are no longer signed in.
    fn clear_cached_attachments_for_hosts(&self, _hosts: &[String]) -> CoreResult<()> {
        Ok(())
    }

    /// Drop every cached attachment copy (identity reset / forget device).
    fn clear_cached_attachments(&self) -> CoreResult<()> {
        Ok(())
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

#[cfg(test)]
mod tests {
    use super::*;
    use crate::api::CoreError;

    struct MinimalBackend;

    impl CoreBackend for MinimalBackend {
        fn load_shell(&self) -> BoxFuture<'_, CoreResult<ShellStatus>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn connect_host(&self, _host_id: &str) -> BoxFuture<'_, CoreResult<ConnectionSnapshot>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn disconnect_host(&self, _host_id: &str) {}
        fn load_session_page(
            &self,
            _request: &SessionListRequest,
        ) -> BoxFuture<'_, CoreResult<SessionList>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn load_session_capabilities(
            &self,
            _key: &SessionKey,
        ) -> BoxFuture<'_, CoreResult<Option<SessionCapabilities>>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn load_model_catalog(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<ModelCatalog>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn read_session_model(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<SessionModel>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn select_session_model(
            &self,
            _key: &SessionKey,
            _provider: &str,
            _model: &str,
            _effort: Option<&str>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn create_session(
            &self,
            _host_id: &str,
            _input: CreateSessionInput,
            _instance_id: Option<&str>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn fork_session(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<ForkOutcome>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn load_history(
            &self,
            _key: &SessionKey,
            _continuation: Option<String>,
        ) -> BoxFuture<'_, CoreResult<HistoryPage>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn send_message(
            &self,
            _key: &SessionKey,
            _text: &str,
            _delivery: DeliveryMode,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn load_queue(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<PendingQueue>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn mutate_queue(
            &self,
            _key: &SessionKey,
            _item_id: &str,
            _action: PendingQueueAction,
            _text: &str,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn interrupt(&self, _key: &SessionKey) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn wait_for_quiescence(
            &self,
            _key: &SessionKey,
            _timeout_ms: u64,
        ) -> BoxFuture<'_, CoreResult<crate::api::WaitObservation>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn resolve_approval(
            &self,
            _host_id: &str,
            _approval_id: &str,
            _approve: bool,
            _digest: &[u8],
            _version: i64,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn answer_questions(
            &self,
            _key: &SessionKey,
            _batch: &QuestionBatchInfo,
            _answers: Vec<QuestionAnswer>,
        ) -> BoxFuture<'_, CoreResult<CommandHandle>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn observe(
            &self,
            _key: &SessionKey,
            _interests: ObservationInterests,
        ) -> BoxFuture<'_, CoreResult<SessionSubscription>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn load_diagnostics(&self) -> BoxFuture<'_, CoreResult<DiagnosticsSnapshot>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn export_diagnostics(&self, _path: &str) -> BoxFuture<'_, CoreResult<ExportManifest>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
        fn download_attachment(
            &self,
            _request: AttachmentRequest,
            _progress: mpsc::UnboundedSender<DownloadProgress>,
            _cancellation: Cancellation,
        ) -> BoxFuture<'_, CoreResult<DownloadOutcome>> {
            Box::pin(async { Err(CoreError::Unsupported) })
        }
    }

    #[tokio::test]
    async fn default_backend_methods_preserve_read_only_contracts() {
        let backend = MinimalBackend;
        let key = SessionKey {
            host_id: "host-1".into(),
            session_id: "session-1".into(),
        };
        assert_eq!(backend.service(), ClientService::Standalone);
        // The default shell read stays authoritative: remote account verification
        // plus a directory probe. The deduplicated options are explicit.
        let default_load = ShellLoadOptions::default();
        assert!(default_load.verify_remote_account);
        assert!(default_load.probe_hosts);
        assert!(!ShellLoadOptions::cache_first().verify_remote_account);
        assert!(ShellLoadOptions::cache_first().probe_hosts);
        assert!(!ShellLoadOptions::local_only().verify_remote_account);
        assert!(!ShellLoadOptions::local_only().probe_hosts);
        assert!(matches!(
            backend.load_shell_with(default_load).await,
            Err(CoreError::Unsupported)
        ));
        assert!(backend
            .cached_hosts()
            .await
            .expect("default cached hosts")
            .is_none());
        backend
            .reset_reconnect("host-1")
            .await
            .expect("default reset reconnect");

        let mut monitor = backend
            .start_host_monitor(vec!["host-1".into()])
            .await
            .expect("default monitor");
        assert_eq!(format!("{monitor:?}"), "HostMonitorSubscription(..)");
        assert!(monitor.changes.recv().await.is_none());
        backend.stop_host_monitor().await.expect("stop monitor");

        let (_tx, events) = mpsc::channel(1);
        let subscription = SessionSubscription { events };
        assert_eq!(format!("{subscription:?}"), "SessionSubscription(..)");

        assert!(matches!(
            backend.load_session_details(&key).await,
            Err(CoreError::Unsupported)
        ));
        assert!(backend
            .load_session_agents("host-1")
            .await
            .expect("agents")
            .is_empty());
        assert!(backend
            .load_session_create_agents("host-1")
            .await
            .expect("create agents")
            .is_empty());
        assert!(!backend
            .session_create_supported("host-1")
            .await
            .expect("create support"));
        assert!(matches!(
            backend.load_host_model_catalog("host-1", None).await,
            Err(CoreError::Unsupported)
        ));
        assert!(matches!(
            backend.load_session_model_catalog(&key).await,
            Err(CoreError::Unsupported)
        ));
        assert!(backend
            .load_cached_history(&key)
            .await
            .expect("cached history")
            .is_none());
        assert!(backend
            .recover_send(&key, "op-1")
            .await
            .expect("recover send")
            .is_none());
        assert!(backend
            .recover_retained_send("op-1", true)
            .await
            .expect("recover retained")
            .is_none());
        let reference =
            crate::history::MessageReference::new(key.clone(), "m-1", "loc-1", "proj-1")
                .expect("reference");
        assert!(matches!(
            backend.read_history_message(&reference).await,
            Err(CoreError::Unsupported)
        ));
        assert_eq!(
            backend
                .load_cached_message_count(&key)
                .await
                .expect("cached count"),
            0
        );
        assert!(backend
            .refresh_command(&key, "cmd-1")
            .await
            .expect("refresh command")
            .is_none());
        assert!(backend
            .load_draft(&key)
            .await
            .expect("load draft")
            .is_none());
        backend.save_draft(&key, "draft").await.expect("save draft");
        backend.clear_draft(&key).await.expect("clear draft");
        backend.forget_device().await.expect("forget device");
        backend
            .forget_local_device()
            .await
            .expect("forget local device");
        backend.revoke_device().await.expect("revoke device");
        assert_eq!(
            backend
                .revoke_cloud_host("host-1")
                .await
                .expect("revoke cloud host"),
            "revoked"
        );

        let (prompt_tx, _prompt_rx) = mpsc::unbounded_channel();
        let (_decision_tx, decision_rx) = mpsc::unbounded_channel();
        assert!(matches!(
            backend
                .pair_standalone("invite", prompt_tx, decision_rx)
                .await,
            Err(CoreError::Unsupported)
        ));
        assert!(matches!(
            backend.cloud_auth_start().await,
            Err(CoreError::Unsupported)
        ));
        assert!(matches!(
            backend.cloud_auth_start_android("prod").await,
            Err(CoreError::Unsupported)
        ));
        assert!(matches!(
            backend.cloud_auth_recover().await,
            Err(CoreError::Unsupported)
        ));
        assert!(matches!(
            backend.cloud_auth_complete("https://cb").await,
            Err(CoreError::Unsupported)
        ));
        backend.cloud_auth_cancel().await.expect("auth cancel");
        assert!(matches!(
            backend.refresh_cloud_account().await,
            Err(CoreError::Unsupported)
        ));
        assert!(backend.cloud_sign_out().await.expect("cloud sign out"));
        assert!(backend
            .cloud_account_sessions()
            .await
            .expect("account sessions")
            .is_empty());
        assert_eq!(
            backend
                .cloud_revoke_session("s-1")
                .await
                .expect("revoke session"),
            "revoked"
        );
        assert_eq!(
            backend
                .cloud_revoke_all_sessions()
                .await
                .expect("revoke all"),
            "revoked"
        );
        assert!(backend
            .cloud_directory()
            .await
            .expect("cloud directory")
            .is_empty());
        assert!(matches!(
            backend.connect_cloud("host-1").await,
            Err(CoreError::Unsupported)
        ));
        backend
            .select_default_host("host-1")
            .await
            .expect("default host");
        backend
            .set_last_session(LastSessionRef {
                host_id: "host-1".into(),
                session_id: "session-1".into(),
                title: "Title".into(),
            })
            .await
            .expect("set last session");
        backend
            .clear_last_session()
            .await
            .expect("clear last session");
        assert!(matches!(
            backend.refresh_diagnostics().await,
            Err(CoreError::Unsupported)
        ));
        backend
            .clear_diagnostics()
            .await
            .expect("clear diagnostics");
        assert!(matches!(
            backend.describe_attachment(&key, "att-1").await,
            Err(CoreError::Unsupported)
        ));
        assert_eq!(
            backend
                .load_retained_operations()
                .await
                .expect("retained ops"),
            RetainedOperations::default()
        );
        assert!(matches!(
            backend.recover_pending_command("op-1").await,
            Err(CoreError::Unsupported)
        ));
    }

    #[tokio::test]
    async fn minimal_backend_controller_error_paths_project_failures() {
        use std::sync::Arc;

        use crate::app_state::{
            AppAction, AppController, LoadStatus, MutationStatus, SessionCreateRequest, SessionRef,
            StoreScope, StoreSnapshot,
        };

        let controller = AppController::new(Arc::new(MinimalBackend));
        let session = SessionRef::new("host-1", "session-1");

        assert!(controller.dispatch(AppAction::RefreshShell).await.is_err());
        assert!(controller
            .dispatch(AppAction::ConnectHost {
                host_id: "host-1".into(),
            })
            .await
            .is_err());
        controller
            .dispatch(AppAction::DisconnectHost {
                host_id: "host-1".into(),
            })
            .await
            .expect("disconnect");
        assert!(controller
            .dispatch(AppAction::LoadSessions {
                host_id: "host-1".into(),
            })
            .await
            .is_err());
        let management = || {
            let StoreSnapshot::All(all) = controller.snapshot(StoreScope::All) else {
                panic!("expected All snapshot");
            };
            all.session_management
        };

        assert!(controller
            .dispatch(AppAction::LoadSessionDetails {
                session: session.clone(),
            })
            .await
            .is_err());
        assert_eq!(management().details_status, LoadStatus::Failed);

        assert!(controller
            .dispatch(AppAction::LoadHostModelCatalog {
                host_id: "host-1".into(),
                instance_id: None,
            })
            .await
            .is_err());
        assert_eq!(management().catalog_status, LoadStatus::Failed);

        assert!(controller
            .dispatch(AppAction::LoadSessionModelCatalog {
                session: session.clone(),
            })
            .await
            .is_err());
        assert_eq!(
            management()
                .inspection
                .expect("session catalog inspection")
                .catalog_status,
            LoadStatus::Failed
        );

        assert!(controller
            .dispatch(AppAction::LoadSessionModel {
                session: session.clone(),
            })
            .await
            .is_err());
        assert_eq!(
            management()
                .inspection
                .expect("session model inspection")
                .session_model_status,
            LoadStatus::Failed
        );

        assert!(controller
            .dispatch(AppAction::CreateSession {
                host_id: "host-1".into(),
                request: SessionCreateRequest {
                    cwd: None,
                    workspace_id: None,
                    agent_preset: None,
                    preferred_session_id: None,
                    instance_id: None,
                },
            })
            .await
            .is_err());
        assert_eq!(management().create.status, MutationStatus::Failed);

        assert!(controller
            .dispatch(AppAction::ForkSessionAt {
                session: session.clone(),
            })
            .await
            .is_err());
        assert_eq!(management().fork.status, MutationStatus::Failed);

        assert!(controller
            .dispatch(AppAction::LoadDiagnostics)
            .await
            .is_err());
        assert!(controller
            .dispatch(AppAction::ExportDiagnostics {
                path: "/tmp/diag.json".into(),
            })
            .await
            .is_err());
        assert!(controller
            .dispatch(AppAction::DescribeAttachment {
                session: session.clone(),
                attachment_ref: "att-1".into(),
            })
            .await
            .is_err());
        assert!(controller
            .dispatch(AppAction::OpenConversation {
                session: session.clone(),
            })
            .await
            .is_err());

        let StoreSnapshot::All(all) = controller.snapshot(StoreScope::All) else {
            panic!("expected All snapshot");
        };
        assert!(all.diagnostics.error.is_some());
    }
}
