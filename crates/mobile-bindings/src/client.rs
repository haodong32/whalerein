//! The `MobileCore` facade exported to Swift.
//!
//! All Swift-facing methods are synchronous. Async Core work runs on a
//! dedicated multi-thread Tokio runtime owned by this object; request/response
//! calls block the calling thread with a bounded timeout. Background pairing
//! and watching publish ordered events into a bounded queue consumed by
//! `pollEvents`.

use std::collections::HashMap;
use std::path::Path;
use std::sync::atomic::{AtomicU64, Ordering};
use std::sync::mpsc::{RecvTimeoutError, Sender};
use std::sync::{Arc, Condvar, Mutex};
use std::time::{Duration, Instant};

use tokio::runtime::Handle;
use tokio::task::AbortHandle;
use whalerein_core::api::{
    Cancellation, ClientConfig, ClientService, Core, DiagnosticExportMode, Environment,
    HistoryContinuity, ObservationInterests, PairingDecision, PairingPrompt, QuestionAnswer,
    SessionEventPayload, SessionKey,
};
use whalerein_core::attachments::{DownloadProgress, DownloadRequest};
use whalerein_core::history::{HistoryContinuation, HistoryPageRequest};
use whalerein_core::CoreError;

use crate::diagnostics::{CoreDiagnosticSink, DiagnosticContext, DiagnosticDispatcher};
use crate::error::{from_core_code, MobileError, CODE_CANCELLED};
use crate::queue::{
    action_is_advertised, PendingQueueItemView, PendingQueueView, QueueAction, QueueMutationView,
};
use crate::secret::{MemorySecretStore, SecretStore, SecretStoreAdapter};
use crate::types::{
    bounded_question_view, convert_update, message_view, operation_status_name,
    question_batch_view, question_guard, question_page_view, questions_view, ApprovalView,
    AttachmentDownloadRequestView, AttachmentDownloadView, AttachmentProgressView,
    AttachmentTransferView, CloudAccountSessionView, CloudAccountStatusView, CloudAccountView,
    CloudAuthAttemptView, CloudConnectResultView, CloudDirectoryHostView, CommandView,
    ConversationEvent, ConversationEventEnvelope, DeliveryChoice, DiagnosticsHostView,
    DiagnosticsReportView, DiagnosticsSnapshotView, HistoryContinuityView, HistoryPageView,
    HostConnectionView, HostSummary, MessageReferenceView, MessageView, PairingPromptView,
    QuestionAnswerView, QuestionBatchView, QuestionCancelReceiptView, QuestionPageView,
    RetainedOperationView, SendOperationView, SessionCapabilitiesView, SessionKeyView,
    SessionSummaryView, WatchEventScope, WatchHistoryBaseline,
};
use crate::wait::{WaitAttempts, WaitResultView, MAX_WAIT_TIMEOUT_MS};

mod account;
mod attachments;
mod controls;
mod diagnostics;
mod drafts;
mod history;
mod operations;
mod pairing;
mod sessions;
mod watch;

/// Request/response budget for listing and local operations.
const QUERY_TIMEOUT: Duration = Duration::from_secs(30);
/// Request/response budget for operations Core may wait on until its TTL.
const COMMAND_TIMEOUT: Duration = Duration::from_secs(60);
/// Upper bound for one follow-up/content-read budget supplied by the caller.
const MAX_FOLLOW_TIMEOUT_MS: u64 = 55_000;
/// How long `pairingStart` waits for Core to produce a prompt.
const PAIRING_PROMPT_TIMEOUT: Duration = Duration::from_secs(20);
/// How long a pending pairing prompt waits for a decision before rejecting.
const PAIRING_DECISION_TIMEOUT: Duration = Duration::from_secs(120);
/// Upper bound for one `pollEvents` call; callers poll repeatedly.
const MAX_POLL_TIMEOUT: Duration = Duration::from_secs(30);
const EVENT_QUEUE_CAPACITY: usize = 512;
const MAX_ID_BYTES: usize = 512;
const MAX_TEXT_BYTES: usize = 256 * 1024;
const MAX_INVITATION_BYTES: usize = 16 * 1024;
/// Bound on an app-supplied platform trust bundle. A real platform store is
/// far smaller; this only rejects absurd input before parsing.
const MAX_CA_PEM_BYTES: usize = 4 * 1024 * 1024;

/// Reject an unusable platform trust bundle before it reaches Core. A real
/// platform store is far smaller than the bound; the check only stops absurd or
/// empty input, while Core still validates the anchors when it opens a
/// transport.
fn platform_trust_pem(pem: Vec<u8>) -> Result<Vec<u8>, MobileError> {
    if pem.is_empty() || pem.len() > MAX_CA_PEM_BYTES {
        return Err(MobileError::invalid_input());
    }
    Ok(pem)
}
const MAX_FINGERPRINT_BYTES: usize = 64;
const MAX_PATH_BYTES: usize = 4096;
const MAX_APP_VERSION_BYTES: usize = 256;
const MAX_CALLBACK_BYTES: usize = 8192;
/// Upper bound for one caller-supplied attachment result wait.
const MAX_ATTACHMENT_WAIT_MS: u64 = 30_000;
/// Upper bound for concurrent app-started attachment transfers.
const MAX_ATTACHMENT_TRANSFERS: usize = 32;

/// Build-time Core package version, recorded by `build.rs`.
pub(crate) const CORE_VERSION: &str = env!("WHALERIN_CORE_VERSION");

#[derive(uniffi::Enum)]
pub enum MobileClientService {
    WhaleReinCloud,
    Standalone,
}

#[derive(uniffi::Enum)]
pub enum MobileCloudEnvironment {
    Production,
    Staging,
    Local,
}

#[uniffi::export]
pub fn write_client_config(
    config_path: String,
    service: MobileClientService,
    data_dir: String,
    cloud_environment: Option<MobileCloudEnvironment>,
    standalone_ca_certificate: Option<String>,
) -> Result<(), MobileError> {
    if config_path.is_empty()
        || config_path.len() > MAX_PATH_BYTES
        || data_dir.is_empty()
        || data_dir.len() > MAX_PATH_BYTES
    {
        return Err(MobileError::invalid_input());
    }
    let service = match service {
        MobileClientService::WhaleReinCloud => ClientService::WhaleReinCloud,
        MobileClientService::Standalone => ClientService::Standalone,
    };
    let mut config = ClientConfig::new(service, data_dir);
    config.cloud_environment = cloud_environment.map(|environment| match environment {
        MobileCloudEnvironment::Production => Environment::Production,
        MobileCloudEnvironment::Staging => Environment::Staging,
        MobileCloudEnvironment::Local => Environment::Local,
    });
    config.standalone_ca_certificate = standalone_ca_certificate.map(Into::into);
    Core::write_config(Path::new(&config_path), &config).map_err(MobileError::from)
}

/// Unified Core version plus git provenance for this binding build.
#[uniffi::export]
pub fn core_revision() -> String {
    env!("WHALERIN_MOBILE_REVISION").to_owned()
}

/// Allocate a non-secret send operation identity before submission.
#[uniffi::export]
pub fn new_operation_id() -> String {
    Core::new_command_id()
}

/// The pinned Android App Link callback for one official Cloud environment.
#[uniffi::export]
pub fn android_redirect_uri(environment: String) -> String {
    whalerein_core::api::android_redirect_uri(&environment).to_owned()
}

impl WatchEventScope {
    fn pending(generation: u64, host_id: String, session_id: String) -> Self {
        Self {
            generation,
            host_id,
            session_id,
            observation_id: None,
        }
    }

    fn with_observation(&self, observation_id: String) -> Self {
        Self {
            observation_id: Some(observation_id),
            ..self.clone()
        }
    }

    fn same_watch(&self, other: &Self) -> bool {
        self.generation == other.generation
            && self.host_id == other.host_id
            && self.session_id == other.session_id
    }
}

impl ConversationEventEnvelope {
    fn unscoped(event: ConversationEvent) -> Self {
        Self { scope: None, event }
    }

    fn scoped(scope: WatchEventScope, event: ConversationEvent) -> Self {
        Self {
            scope: Some(scope),
            event,
        }
    }
}

/// Bounded, drop-oldest event queue with an explicit loss counter.
///
/// A burst larger than the capacity keeps the newest events and reports how
/// many older ones were discarded on the next poll. Memory never grows past
/// `EVENT_QUEUE_CAPACITY`.
///
/// Watch-scoped entries are only accepted for the active watch. Replacing the
/// watch removes every entry from the previous one, so a consumer that pauses
/// across `startWatch` can never observe the old session's events as the new
/// session's events. Pairing and command events stay queued.
struct EventQueue {
    shared: Mutex<EventQueueState>,
    ready: Condvar,
}

#[derive(Default)]
struct EventQueueState {
    events: std::collections::VecDeque<ConversationEventEnvelope>,
    dropped: u64,
    watch_dropped: Option<(WatchEventScope, u64)>,
    active_watch: Option<WatchEventScope>,
}

impl EventQueue {
    fn new() -> Self {
        Self {
            shared: Mutex::new(EventQueueState::default()),
            ready: Condvar::new(),
        }
    }

    /// Queue an event that does not belong to a watch. These survive watch
    /// replacement because they describe independent activity (pairing, a
    /// command receipt, a bounded-queue loss notice).
    fn push(&self, event: ConversationEvent) {
        let mut state = self.lock();
        Self::enqueue(&mut state, ConversationEventEnvelope::unscoped(event));
        drop(state);
        self.ready.notify_one();
    }

    /// Start a new watch scope, discarding queued output from every replaced
    /// watch. Unscoped events remain in order.
    fn begin_watch(&self, scope: &WatchEventScope) {
        let mut state = self.lock();
        state.events.retain(|entry| entry.scope.is_none());
        state.watch_dropped = None;
        state.active_watch = Some(scope.clone());
    }

    /// Register the Core producer so later output and termination keep its identity.
    fn attach_watch(&self, scope: &WatchEventScope) -> bool {
        let mut state = self.lock();
        let Some(active) = state.active_watch.as_mut() else {
            return false;
        };
        if !active.same_watch(scope) || active.observation_id.is_some() {
            return false;
        }
        *active = scope.clone();
        true
    }

    /// Queue output produced by the active watch.
    ///
    /// A late callback from a replaced watch is dropped here even if it passed
    /// its generation check just before replacement.
    fn push_watch(&self, scope: &WatchEventScope, event: ConversationEvent) {
        let mut state = self.lock();
        if !state
            .active_watch
            .as_ref()
            .is_some_and(|active| active == scope)
        {
            return;
        }
        Self::enqueue(
            &mut state,
            ConversationEventEnvelope::scoped(scope.clone(), event),
        );
        drop(state);
        self.ready.notify_one();
    }

    /// End a watch and queue its terminal event.
    ///
    /// A stale terminal from a replaced watch cannot clear its successor.
    fn end_watch(&self, scope: &WatchEventScope) {
        let mut state = self.lock();
        let Some(stored) = state.active_watch.as_ref().filter(|active| {
            active.same_watch(scope)
                && (scope.observation_id.is_none() || active.observation_id == scope.observation_id)
        }) else {
            return;
        };
        let stored = stored.clone();
        state.active_watch = None;
        Self::enqueue(
            &mut state,
            ConversationEventEnvelope::scoped(stored, ConversationEvent::WatchEnded),
        );
        drop(state);
        self.ready.notify_one();
    }

    fn enqueue(state: &mut EventQueueState, entry: ConversationEventEnvelope) {
        if state.events.len() >= EVENT_QUEUE_CAPACITY {
            if let Some(scope) = state.events.pop_front().and_then(|entry| entry.scope) {
                let (_, count) = state.watch_dropped.get_or_insert((scope, 0));
                *count = count.saturating_add(1);
            } else {
                state.dropped = state.dropped.saturating_add(1);
            }
        }
        state.events.push_back(entry);
    }

    fn poll(&self, timeout: Duration) -> Vec<ConversationEventEnvelope> {
        self.poll_waiting(timeout, || {})
    }

    fn poll_waiting(
        &self,
        timeout: Duration,
        before_wait: impl FnOnce(),
    ) -> Vec<ConversationEventEnvelope> {
        let mut before_wait = Some(before_wait);
        let deadline = Instant::now() + timeout;
        let mut state = self.lock();
        loop {
            if !state.events.is_empty() || state.dropped > 0 || state.watch_dropped.is_some() {
                break;
            }
            let now = Instant::now();
            if now >= deadline {
                break;
            }
            if let Some(before_wait) = before_wait.take() {
                before_wait();
            }
            let (next, _) = self
                .ready
                .wait_timeout(state, deadline - now)
                .unwrap_or_else(|poisoned| poisoned.into_inner());
            state = next;
        }
        let mut events = Vec::with_capacity(state.events.len() + 2);
        if state.dropped > 0 {
            events.push(ConversationEventEnvelope::unscoped(
                ConversationEvent::DroppedEvents {
                    count: state.dropped,
                },
            ));
            state.dropped = 0;
        }
        if let Some((scope, count)) = state.watch_dropped.take() {
            events.push(ConversationEventEnvelope::scoped(
                scope,
                ConversationEvent::DroppedEvents { count },
            ));
        }
        events.extend(state.events.drain(..));
        events
    }

    fn lock(&self) -> std::sync::MutexGuard<'_, EventQueueState> {
        self.shared
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// One terminal transfer outcome. The shape keeps the stable error code and
/// message separate from the verified download so Swift never inspects Core
/// text to tell a cancellation from an integrity failure.
struct AttachmentTerminal {
    state: &'static str,
    download: Option<AttachmentDownloadView>,
    error: Option<MobileError>,
}

/// Shared state for one app-started verified attachment download.
struct AttachmentTransferState {
    id: String,
    progress: Mutex<AttachmentProgressView>,
    terminal: Mutex<Option<AttachmentTerminal>>,
    notify: Condvar,
    cancellation: Cancellation,
}

impl AttachmentTransferState {
    fn new(id: String) -> Self {
        Self {
            id,
            progress: Mutex::new(AttachmentProgressView {
                received: 0,
                total: 0,
            }),
            terminal: Mutex::new(None),
            notify: Condvar::new(),
            cancellation: Cancellation::new(),
        }
    }

    fn set_progress(&self, progress: DownloadProgress) {
        if let Ok(mut current) = self.progress.lock() {
            *current = progress.into();
        }
        self.notify.notify_all();
    }

    fn finish(&self, terminal: AttachmentTerminal) {
        if let Ok(mut current) = self.terminal.lock() {
            *current = Some(terminal);
        }
        self.notify.notify_all();
    }

    fn view(&self, terminal: Option<AttachmentTerminal>) -> AttachmentTransferView {
        let progress = self
            .progress
            .lock()
            .map(|value| *value)
            .unwrap_or(AttachmentProgressView {
                received: 0,
                total: 0,
            });
        match terminal {
            Some(terminal) => AttachmentTransferView {
                download_id: self.id.clone(),
                state: terminal.state.into(),
                progress,
                download: terminal.download,
                error_code: terminal.error.as_ref().map(|error| error.code().to_owned()),
                error_message: terminal
                    .error
                    .as_ref()
                    .map(|error| error.message().to_owned()),
            },
            None => AttachmentTransferView {
                download_id: self.id.clone(),
                state: "running".into(),
                progress,
                download: None,
                error_code: None,
                error_message: None,
            },
        }
    }
}

/// Bounded registry of app-started attachment transfers.
#[derive(Default)]
struct AttachmentTransfers {
    next: AtomicU64,
    transfers: Mutex<HashMap<String, Arc<AttachmentTransferState>>>,
}

impl AttachmentTransfers {
    fn insert(&self, state: Arc<AttachmentTransferState>) -> Result<(), MobileError> {
        let mut transfers = self
            .transfers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if transfers.len() >= MAX_ATTACHMENT_TRANSFERS {
            return Err(MobileError::conflict());
        }
        transfers.insert(state.id.clone(), state);
        Ok(())
    }

    fn get(&self, id: &str) -> Option<Arc<AttachmentTransferState>> {
        self.transfers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(id)
            .cloned()
    }

    fn remove(&self, id: &str) {
        self.transfers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .remove(id);
    }

    fn cancel_all(&self) {
        let transfers = self
            .transfers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        for transfer in transfers.values() {
            transfer.cancellation.cancel();
        }
    }
}

/// Owns the multi-thread runtime on a dedicated thread.
///
/// FFI calls use `Handle::block_on`; the thread that built the runtime keeps it
/// alive and drops it after shutdown, so dropping `MobileCore` joins cleanly.
struct RuntimeHost {
    handle: Handle,
    shutdown: Option<tokio::sync::oneshot::Sender<()>>,
    thread: Option<std::thread::JoinHandle<()>>,
}

impl RuntimeHost {
    fn start() -> Result<Self, MobileError> {
        let (handle_tx, handle_rx) = std::sync::mpsc::channel();
        let (shutdown_tx, shutdown_rx) = tokio::sync::oneshot::channel();
        let thread = std::thread::Builder::new()
            .name("whalerein-mobile-runtime".into())
            .spawn(move || {
                let runtime = match tokio::runtime::Builder::new_multi_thread()
                    .worker_threads(2)
                    .enable_all()
                    .build()
                {
                    Ok(runtime) => runtime,
                    Err(_) => {
                        let _ = handle_tx.send(None);
                        return;
                    }
                };
                if handle_tx.send(Some(runtime.handle().clone())).is_err() {
                    return;
                }
                runtime.block_on(async move {
                    let _ = shutdown_rx.await;
                });
            })
            .map_err(|_| MobileError::internal())?;
        let Some(handle) = handle_rx.recv().ok().flatten() else {
            let _ = thread.join();
            return Err(MobileError::internal());
        };
        Ok(Self {
            handle,
            shutdown: Some(shutdown_tx),
            thread: Some(thread),
        })
    }

    fn shutdown(&mut self) {
        if let Some(shutdown) = self.shutdown.take() {
            let _ = shutdown.send(());
        }
        if let Some(thread) = self.thread.take() {
            let _ = thread.join();
        }
    }
}

impl Drop for RuntimeHost {
    fn drop(&mut self) {
        self.shutdown();
    }
}

/// A pending or completed pairing attempt.
#[derive(Default)]
struct PairingState {
    generation: u64,
    running: bool,
    decision: Option<Sender<PairingDecision>>,
    abort: Option<AbortHandle>,
    outcome: Option<crate::StandalonePairingOutcomeView>,
}

/// The currently active watch.
#[derive(Default)]
struct WatchState {
    generation: u64,
    host_id: String,
    session_id: String,
    active: bool,
    watch: Option<AbortHandle>,
    /// Dropped with the watch task. Waiting for disconnect before starting the
    /// replacement prevents two Core observations from racing the profile
    /// lease and the one-observation constraint.
    watch_stopped: Option<std::sync::mpsc::Receiver<()>>,
}

/// Signals the end of one watch task when the task (or its future) is dropped.
struct WatchStopSignal(Option<Sender<()>>);

impl Drop for WatchStopSignal {
    fn drop(&mut self) {
        if let Some(sender) = self.0.take() {
            let _ = sender.send(());
        }
    }
}

fn open_mobile_core(
    config_path: String,
    secret_store: Arc<dyn SecretStore>,
    app_version: String,
    diagnostics: Option<whalerein_core::api::DiagnosticContext>,
    dispatcher: Option<Arc<DiagnosticDispatcher>>,
    platform_roots: Option<Vec<u8>>,
) -> Result<Arc<MobileCore>, MobileError> {
    if config_path.is_empty() || config_path.len() > MAX_PATH_BYTES {
        return Err(MobileError::invalid_input());
    }
    if app_version.len() > MAX_APP_VERSION_BYTES {
        return Err(MobileError::invalid_input());
    }
    let runtime = RuntimeHost::start()?;
    let secrets = Arc::new(SecretStoreAdapter::new(secret_store));
    let path = Path::new(&config_path);
    let core = match diagnostics {
        Some(context) => {
            Core::open_with_diagnostics_and_platform_roots(path, secrets, context, platform_roots)
        }
        None => Core::open_with_platform_roots(path, secrets, platform_roots),
    }
    .map_err(MobileError::from)?;
    Ok(Arc::new(MobileCore {
        core,
        runtime,
        events: Arc::new(EventQueue::new()),
        app_version,
        pairing: Arc::new(Mutex::new(PairingState::default())),
        pairing_generation: Arc::new(AtomicU64::new(0)),
        watch: Arc::new(Mutex::new(WatchState::default())),
        watch_generation: Arc::new(AtomicU64::new(0)),
        wait_attempts: WaitAttempts::default(),
        attachment_transfers: Arc::new(AttachmentTransfers::default()),
        monitor: Arc::new(Mutex::new(None)),
        monitored: Arc::new(Mutex::new(Vec::new())),
        _diagnostics: dispatcher,
    }))
}

/// Swift-facing Core facade. See `README.md` for the exported surface.
#[derive(uniffi::Object)]
pub struct MobileCore {
    core: Core,
    runtime: RuntimeHost,
    events: Arc<EventQueue>,
    app_version: String,
    pairing: Arc<Mutex<PairingState>>,
    pairing_generation: Arc<AtomicU64>,
    watch: Arc<Mutex<WatchState>>,
    watch_generation: Arc<AtomicU64>,
    wait_attempts: WaitAttempts,
    attachment_transfers: Arc<AttachmentTransfers>,
    /// The app-level Host connection probe. Host-scoped, independent of any
    /// watch.
    monitor: Arc<Mutex<Option<AbortHandle>>>,
    monitored: Arc<Mutex<Vec<String>>>,
    /// Keeps the diagnostic dispatcher alive for the lifetime of the handle.
    _diagnostics: Option<Arc<DiagnosticDispatcher>>,
}

#[uniffi::export]
impl MobileCore {
    /// Create a Core instance backed by `secretStore`.
    ///
    /// `configPath` is selected by the app inside its persistent sandbox.
    #[uniffi::constructor]
    pub fn new(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        app_version: String,
    ) -> Result<Arc<Self>, MobileError> {
        open_mobile_core(config_path, secret_store, app_version, None, None, None)
    }

    /// Create a Core instance that forwards Core's redacted diagnostics to
    /// `sink` from the moment Core opens. The receiver is invoked on the
    /// binding's bounded delivery thread, never on the caller's thread.
    #[uniffi::constructor]
    pub fn new_with_diagnostic_sink(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        app_version: String,
        sink: Arc<dyn CoreDiagnosticSink>,
    ) -> Result<Arc<Self>, MobileError> {
        let context = DiagnosticContext::new(sink);
        Self::new_with_diagnostic_context(config_path, secret_store, app_version, context)
    }

    /// Open Core with a diagnostic context reserved before configuration is
    /// loaded, so startup failures stay observable and the supplied trace ID
    /// can be used for correlation.
    #[uniffi::constructor]
    pub fn new_with_diagnostic_context(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        app_version: String,
        context: Arc<DiagnosticContext>,
    ) -> Result<Arc<Self>, MobileError> {
        let core_context = context.take_core().ok_or_else(MobileError::conflict)?;
        open_mobile_core(
            config_path,
            secret_store,
            app_version,
            Some(core_context),
            Some(context.dispatcher()),
            None,
        )
    }

    /// Create a Core instance whose system trust comes from platform anchors
    /// the app supplies as data.
    ///
    /// Used where Rust cannot enumerate the platform certificate store. The
    /// bundle is read once at construction; there is no process-global state
    /// and no ordering requirement beyond this call.
    #[uniffi::constructor]
    pub fn new_with_diagnostic_context_and_platform_trust(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        app_version: String,
        context: Arc<DiagnosticContext>,
        pem: Vec<u8>,
    ) -> Result<Arc<Self>, MobileError> {
        let platform_trust = platform_trust_pem(pem)?;
        let core_context = context.take_core().ok_or_else(MobileError::conflict)?;
        open_mobile_core(
            config_path,
            secret_store,
            app_version,
            Some(core_context),
            Some(context.dispatcher()),
            Some(platform_trust),
        )
    }

    /// Create a Core instance whose system trust comes from platform anchors
    /// the app supplies as data, without a diagnostic context.
    #[uniffi::constructor]
    pub fn new_with_platform_trust(
        config_path: String,
        secret_store: Arc<dyn SecretStore>,
        app_version: String,
        pem: Vec<u8>,
    ) -> Result<Arc<Self>, MobileError> {
        let platform_trust = platform_trust_pem(pem)?;
        open_mobile_core(
            config_path,
            secret_store,
            app_version,
            None,
            None,
            Some(platform_trust),
        )
    }

    /// Create a Core instance with a process-local secret store.
    ///
    /// Intended for Simulator and Rust tests: secrets are lost on exit and are
    /// never written to disk. Production uses `new` with the Keychain store.
    #[uniffi::constructor]
    pub fn new_with_memory_secret_store(
        config_path: String,
        app_version: String,
    ) -> Result<Arc<Self>, MobileError> {
        Self::new(config_path, MemorySecretStore::new(), app_version)
    }

    /// Build-time provenance: `<git-sha>[-dirty] core:<version>`.
    pub fn core_revision(&self) -> String {
        core_revision()
    }

    /// Inspect selected paths and local service and authorization state.
    pub fn status(&self) -> Result<crate::types::ClientStatusView, MobileError> {
        self.run(QUERY_TIMEOUT, self.core.status()).map(Into::into)
    }

    /// The default Host recorded for this client instance, if any.
    ///
    /// The record lives in this instance's Core data directory, so another
    /// instance never sees or overwrites it.
    pub fn default_host(&self) -> Result<Option<String>, MobileError> {
        self.core.default_host().map_err(MobileError::from)
    }

    /// Persist `host_id` as the default Host after Core confirms it is
    /// authorized and reachable. Only the selected instance is affected.
    pub fn select_default_host(&self, host_id: String) -> Result<(), MobileError> {
        validate_id(&host_id)?;
        self.run(QUERY_TIMEOUT, self.core.select_default_host(&host_id))
    }

    /// The Cloud app session identity retained for this instance, when signed in.
    pub fn current_cloud_session_id(&self) -> Result<Option<String>, MobileError> {
        self.core
            .current_cloud_session_id()
            .map_err(MobileError::from)
    }

    /// Forget the local device identity and pairing material.
    pub fn forget_device(&self) -> Result<(), MobileError> {
        self.stop_watch();
        self.core.forget_device().map_err(MobileError::from)
    }

    /// Forget the local identity only. Remote Cloud or Standalone grants stay
    /// intact, so the same device record can be recovered later.
    pub fn forget_local_device(&self) -> Result<(), MobileError> {
        self.stop_watch();
        self.core.forget_local_device().map_err(MobileError::from)
    }

    /// Revoke this device's grants while keeping the profile identity.
    pub fn revoke(&self) -> Result<(), MobileError> {
        self.run(COMMAND_TIMEOUT, self.core.revoke())?;
        self.stop_watch();
        Ok(())
    }

    /// Revoke this device's grant for exactly one Cloud Host and return the
    /// resulting server state. Other Host grants stay intact.
    pub fn revoke_cloud_host(&self, host_id: String) -> Result<String, MobileError> {
        validate_id(&host_id)?;
        let outcome = self.run(COMMAND_TIMEOUT, self.core.revoke_cloud(&host_id))?;
        Ok(match outcome.state {
            whalerein_core::api::CloudRevocationState::Revoked => "revoked",
            whalerein_core::api::CloudRevocationState::RevocationPending => "revocation_pending",
        }
        .to_owned())
    }
}

impl MobileCore {
    fn lock_pairing(&self) -> std::sync::MutexGuard<'_, PairingState> {
        self.pairing
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn lock_watch(&self) -> std::sync::MutexGuard<'_, WatchState> {
        self.watch
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }

    fn next_pairing_generation(&self) -> u64 {
        self.pairing_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    fn next_watch_generation(&self) -> u64 {
        self.watch_generation.fetch_add(1, Ordering::SeqCst) + 1
    }

    /// Queue a command event under its own session identity.
    fn publish_command(
        &self,
        session: &SessionKey,
        handle: whalerein_core::api::CommandHandle,
    ) -> CommandView {
        let view = CommandView::from(handle);
        self.events.push(ConversationEvent::CommandStatus {
            session: SessionKeyView::from(session),
            command: view.clone(),
        });
        view
    }

    fn clear_pairing(&self, generation: u64) {
        let mut state = self.lock_pairing();
        if state.generation == generation {
            state.running = false;
            state.decision = None;
        }
    }

    /// Block the calling thread for one Core request with a bounded timeout.
    ///
    /// Must not be called from inside a Tokio runtime; all FFI entry points are
    /// synchronous, so this is only reachable from the calling thread.
    fn run<F, T>(&self, timeout: Duration, future: F) -> Result<T, MobileError>
    where
        F: std::future::Future<Output = Result<T, CoreError>>,
    {
        match self
            .runtime
            .handle
            .block_on(async move { tokio::time::timeout(timeout, future).await })
        {
            Ok(Ok(value)) => Ok(value),
            Ok(Err(error)) => Err(MobileError::from(error)),
            Err(_) => Err(MobileError::timeout()),
        }
    }
}

impl Drop for MobileCore {
    fn drop(&mut self) {
        self.wait_attempts.cancel_all();
        self.attachment_transfers.cancel_all();
        self.watch_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = self.lock_watch();
            state.active = false;
            if let Some(abort) = state.watch.take() {
                abort.abort();
            }
        }
        if let Some(abort) = self.monitor.lock().expect("monitor").take() {
            abort.abort();
        }
        self.pairing_generation.fetch_add(1, Ordering::SeqCst);
        {
            let mut state = self.lock_pairing();
            state.running = false;
            state.decision = None;
            if let Some(abort) = state.abort.take() {
                abort.abort();
            }
        }
        self.runtime.shutdown();
    }
}

/// Push one authoritative Host transition on the app-level queue.
fn push_host_connection(events: &EventQueue, snapshot: &whalerein_core::api::ConnectionSnapshot) {
    events.push(ConversationEvent::HostConnection {
        host_id: snapshot.host_id.clone(),
        state: snapshot.state.as_str().to_owned(),
        code: snapshot.code.clone(),
        since_unix_ms: snapshot.since_unix_ms,
    });
}

fn connection_view(snapshot: whalerein_core::api::ConnectionSnapshot) -> HostConnectionView {
    HostConnectionView {
        host_id: snapshot.host_id,
        state: snapshot.state.as_str().to_owned(),
        code: snapshot.code,
        since_unix_ms: snapshot.since_unix_ms,
    }
}

fn retained_send_view(operation: &whalerein_core::api::SendOperation) -> RetainedOperationView {
    let status = operation
        .receipt
        .as_ref()
        .map(|receipt| operation_status_name(receipt.status))
        .unwrap_or("submitted");
    RetainedOperationView {
        operation_id: operation.operation_id.clone(),
        kind: "send".into(),
        host_id: Some(operation.target.host_id.clone()),
        session_id: Some(operation.target.session_id.clone()),
        status: status.to_owned(),
        receipt: operation.receipt.clone().map(Into::into),
        reply: None,
        content: None,
        read_error: None,
    }
}

fn validate_operation_id(value: &str) -> Result<(), MobileError> {
    if value.len() != 32 || !value.bytes().all(|byte| byte.is_ascii_hexdigit()) {
        return Err(MobileError::invalid_input());
    }
    Ok(())
}

fn validate_id(value: &str) -> Result<(), MobileError> {
    if value.is_empty()
        || value.len() > MAX_ID_BYTES
        || value.chars().any(|character| character.is_control())
    {
        return Err(MobileError::invalid_input());
    }
    Ok(())
}

fn validate_text(text: &str) -> Result<(), MobileError> {
    if text.trim().is_empty() || text.len() > MAX_TEXT_BYTES {
        return Err(MobileError::invalid_input());
    }
    Ok(())
}

fn validate_fingerprint(fingerprint: &str) -> Result<(), MobileError> {
    if fingerprint.len() != MAX_FINGERPRINT_BYTES
        || !fingerprint.bytes().all(|byte| byte.is_ascii_hexdigit())
    {
        return Err(MobileError::invalid_input());
    }
    Ok(())
}

fn snapshot_view(
    snapshot: whalerein_core::api::DiagnosticsSnapshot,
    app_version: &str,
) -> DiagnosticsSnapshotView {
    DiagnosticsSnapshotView {
        schema: snapshot.schema,
        capture_id: snapshot.capture_id,
        capture_time_unix_ms: snapshot.capture_time_unix_ms,
        bytes: snapshot.bytes,
        text: snapshot.text,
        summary: snapshot.summary,
        redaction_fields: snapshot.redaction_fields,
        last_failure_code: snapshot.last_failure_code,
        hosts: snapshot
            .hosts
            .into_iter()
            .map(|host| DiagnosticsHostView {
                label: host.label,
                host_ref: host.host_ref,
                connection_state: host.connection_state,
            })
            .collect(),
        app_version: app_version.to_owned(),
        core_version: CORE_VERSION.to_owned(),
    }
}

fn decode_digest(digest_hex: &str) -> Result<Vec<u8>, MobileError> {
    let digest = hex::decode(digest_hex).map_err(|_| MobileError::invalid_input())?;
    if digest.len() != 32 {
        return Err(MobileError::invalid_input());
    }
    Ok(digest)
}

#[cfg(test)]
mod tests {
    use super::*;

    use crate::BlockView;

    fn payloads(events: Vec<ConversationEventEnvelope>) -> Vec<ConversationEvent> {
        events.into_iter().map(|entry| entry.event).collect()
    }

    fn queue_with(capacity: usize) -> EventQueue {
        // The production capacity is fixed; tests fill it directly.
        let queue = EventQueue::new();
        {
            let mut state = queue.lock();
            for index in 0..capacity {
                state.events.push_back(ConversationEventEnvelope::unscoped(
                    ConversationEvent::HostConnection {
                        host_id: format!("h{index}"),
                        state: "connected".into(),
                        code: None,
                        since_unix_ms: 0,
                    },
                ));
            }
        }
        queue
    }

    #[test]
    fn poll_returns_promptly_when_empty() {
        let queue = EventQueue::new();
        let started = Instant::now();
        assert!(queue.poll(Duration::from_millis(50)).is_empty());
        assert!(started.elapsed() < Duration::from_secs(2));
    }

    #[test]
    fn poll_wakes_on_push() {
        let queue = Arc::new(EventQueue::new());
        let producer = queue.clone();
        let thread = std::thread::spawn(move || {
            std::thread::sleep(Duration::from_millis(20));
            producer.push(ConversationEvent::WatchEnded);
        });
        let events = payloads(queue.poll(Duration::from_secs(5)));
        thread.join().unwrap();
        assert_eq!(events, vec![ConversationEvent::WatchEnded]);
    }

    #[test]
    fn overflow_drops_oldest_and_reports_the_count() {
        let queue = queue_with(EVENT_QUEUE_CAPACITY);
        for index in 0..3 {
            queue.push(ConversationEvent::HostConnection {
                host_id: format!("new{index}"),
                state: "connected".into(),
                code: None,
                since_unix_ms: 0,
            });
        }
        let events = payloads(queue.poll(Duration::ZERO));
        assert_eq!(
            events.first(),
            Some(&ConversationEvent::DroppedEvents { count: 3 })
        );
        assert_eq!(events.len(), EVENT_QUEUE_CAPACITY + 1);
        match events.get(1) {
            Some(ConversationEvent::HostConnection { host_id, .. }) => assert_eq!(host_id, "h3"),
            other => panic!("unexpected first retained event: {other:?}"),
        }
        match events.last() {
            Some(ConversationEvent::HostConnection { host_id, .. }) => assert_eq!(host_id, "new2"),
            other => panic!("unexpected last event: {other:?}"),
        }
        // The loss counter is reported once.
        assert!(queue.poll(Duration::ZERO).is_empty());
    }

    #[test]
    fn overflow_notice_keeps_the_watch_scope_and_is_discarded_on_replacement() {
        let queue = EventQueue::new();
        let first = scope(1, "host-1", "session-1").with_observation("first".into());
        let second = scope(2, "host-1", "session-1").with_observation("second".into());
        queue.begin_watch(&first);
        for _ in 0..=EVENT_QUEUE_CAPACITY {
            queue.push_watch(&first, preview("synthetic"));
        }
        let events = queue.poll(Duration::ZERO);
        assert_eq!(
            events.first(),
            Some(&ConversationEventEnvelope::scoped(
                first.clone(),
                ConversationEvent::DroppedEvents { count: 1 },
            )),
        );

        for _ in 0..=EVENT_QUEUE_CAPACITY {
            queue.push_watch(&first, preview("synthetic"));
        }
        queue.begin_watch(&second);
        assert!(queue.poll(Duration::ZERO).is_empty());
    }

    #[test]
    fn queue_never_exceeds_capacity() {
        let queue = queue_with(EVENT_QUEUE_CAPACITY);
        queue.push(ConversationEvent::WatchEnded);
        assert_eq!(queue.lock().events.len(), EVENT_QUEUE_CAPACITY);
    }

    fn scope(generation: u64, host_id: &str, session_id: &str) -> WatchEventScope {
        WatchEventScope::pending(generation, host_id.into(), session_id.into())
    }

    fn message(id: &str, text: &str) -> ConversationEvent {
        ConversationEvent::Message {
            origin: None,
            preview_prefix: None,
            message: MessageView {
                delivery_id: None,
                message_id: id.into(),
                role: "assistant".into(),
                blocks: vec![BlockView {
                    block_id: "text".into(),
                    kind: "text".into(),
                    text: text.into(),
                    tool_name: None,
                    tool_activity: None,
                    notice: None,
                    attachment: None,
                }],
                created_at_unix_ms: 1,
            },
        }
    }

    fn preview(text: &str) -> ConversationEvent {
        ConversationEvent::Preview {
            attempt: crate::types::AttemptRefView {
                live_epoch: "epoch".into(),
                attempt_id: "attempt-old".into(),
            },
            block_id: "block-old".into(),
            kind: "text".into(),
            text: text.into(),
            replace: false,
            incomplete: true,
        }
    }

    #[test]
    fn replacement_drops_queued_old_watch_output_but_keeps_independent_events() {
        let queue = EventQueue::new();
        let old = scope(1, "host-1", "session-1");
        queue.begin_watch(&old);
        queue.push_watch(&old, message("old-message", "old committed text"));
        queue.push_watch(&old, preview("old preview text"));
        queue.push(ConversationEvent::PairingFinished {
            host_id: Some("host-1".into()),
            code: None,
        });
        queue.push(ConversationEvent::CommandStatus {
            session: SessionKeyView::from(&SessionKey {
                host_id: "host-1".into(),
                session_id: "session-1".into(),
            }),
            command: CommandView {
                request_id: "request-1".into(),
                command_id: "command-1".into(),
                status: "succeeded".into(),
                message_id: None,
                delivery_id: None,
            },
        });
        queue.push(ConversationEvent::HostConnection {
            host_id: "host-1".into(),
            state: "connected".into(),
            code: None,
            since_unix_ms: 1,
        });
        queue.end_watch(&old);

        let new = scope(2, "host-1", "session-2");
        queue.begin_watch(&new);
        // A late callback or terminal from the replaced watch must not be
        // accepted and must not clear the replacement's scope.
        queue.end_watch(&old);
        queue.push_watch(&old, message("late-old", "late old text"));
        queue.push_watch(&new, message("new-message", "new committed text"));
        queue.push_watch(&new, preview("new preview text"));

        let batch = queue.poll(Duration::ZERO);
        assert_eq!(batch.len(), 5);
        assert!(batch[..3].iter().all(|entry| entry.scope.is_none()));
        assert!(batch[3..]
            .iter()
            .all(|entry| entry.scope.as_ref() == Some(&new)));
        let events = payloads(batch);
        assert!(matches!(
            events.first(),
            Some(ConversationEvent::PairingFinished { .. })
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            ConversationEvent::CommandStatus { command, .. } if command.command_id == "command-1"
        )));
        assert!(events.iter().any(|event| matches!(
            event,
            ConversationEvent::HostConnection { host_id, .. } if host_id == "host-1"
        )));
        assert!(events.iter().any(
            |event| matches!(event, ConversationEvent::Message { message, .. } if message.message_id == "new-message")
        ));
        assert!(events.iter().any(|event| matches!(
            event,
            ConversationEvent::Preview { text, .. } if text == "new preview text"
        )));
        assert!(
            !events.iter().any(|event| matches!(
                event,
                ConversationEvent::Message { message, .. } if message.message_id == "old-message"
            )),
            "queued old-watch message leaked into the new watch: {events:?}"
        );
        assert!(
            !events.iter().any(|event| matches!(
                event,
                ConversationEvent::Preview { text, .. } if text == "old preview text"
            )),
            "queued old-watch preview leaked into the new watch: {events:?}"
        );
        assert!(
            !events
                .iter()
                .any(|event| matches!(event, ConversationEvent::WatchEnded)),
            "the replaced watch's pending watchEnded survived"
        );

        // The new watch keeps working and ends normally.
        queue.end_watch(&new);
        assert_eq!(
            queue.poll(Duration::ZERO),
            vec![ConversationEventEnvelope::scoped(
                new.clone(),
                ConversationEvent::WatchEnded
            )]
        );
        // Nothing from the ended watch is accepted afterwards.
        queue.push_watch(&new, message("after-end", "after end"));
        assert!(queue.poll(Duration::ZERO).is_empty());
    }

    #[test]
    fn queued_events_retain_producer_session_and_observation_identity() {
        let queue = EventQueue::new();
        let pending = scope(7, "host-1", "session-1");
        queue.begin_watch(&pending);
        queue.push_watch(
            &pending,
            ConversationEvent::HostConnection {
                host_id: "host-1".into(),
                state: "connected".into(),
                code: None,
                since_unix_ms: 0,
            },
        );
        let observed = pending.with_observation("obs-42".into());
        assert!(queue.attach_watch(&observed));
        queue.push_watch(&observed, message("m-1", "producer scoped text"));
        let foreign = pending.with_observation("foreign-obs".into());
        queue.push_watch(&foreign, preview("foreign observation"));
        // A different Core observation identity cannot be relabelled as the
        // active watch; the binding generation is the replacement fence.
        let stale = scope(8, "host-1", "session-1").with_observation("obs-old".into());
        queue.push_watch(&stale, preview("relabelled stale output"));
        let events = queue.poll(Duration::ZERO);
        assert_eq!(events.len(), 2);
        assert_eq!(events[0].scope.as_ref(), Some(&pending));
        assert_eq!(events[1].scope.as_ref(), Some(&observed));
        assert!(
            !events
                .iter()
                .any(|event| matches!(event.event, ConversationEvent::Preview { .. })),
            "an old observation generation leaked: {events:?}"
        );
    }

    #[test]
    fn poll_spanning_replacement_keeps_the_same_session_reopen_producer() {
        let queue = Arc::new(EventQueue::new());
        let first = scope(1, "host-1", "session-1").with_observation("first-observation".into());
        let reopened =
            scope(2, "host-1", "session-1").with_observation("reopened-observation".into());
        queue.begin_watch(&first);
        let waiting = Arc::new(std::sync::Barrier::new(2));
        let poller = {
            let queue = Arc::clone(&queue);
            let waiting = Arc::clone(&waiting);
            std::thread::spawn(move || {
                queue.poll_waiting(Duration::from_secs(5), || {
                    waiting.wait();
                })
            })
        };
        waiting.wait();

        queue.begin_watch(&reopened);
        queue.end_watch(&first);
        queue.push_watch(&first, message("late", "synthetic old message"));
        let baseline = ConversationEvent::HistorySnapshot {
            page: HistoryPageView {
                source: "online".into(),
                projection: "projection".into(),
                complete: true,
                messages: Vec::new(),
                activities: Vec::new(),
                continuation: None,
            },
            continuity: HistoryContinuityView::Continuous,
        };
        queue.push_watch(&reopened, baseline.clone());

        let batch = poller.join().expect("read from blocked poll");
        assert_eq!(batch.len(), 1);
        assert_eq!(batch[0].scope.as_ref(), Some(&reopened));
        assert_eq!(batch[0].event, baseline);

        queue.end_watch(&reopened);
        assert_eq!(
            queue.poll(Duration::ZERO),
            vec![ConversationEventEnvelope::scoped(
                reopened,
                ConversationEvent::WatchEnded
            )],
        );
    }

    #[test]
    fn identical_session_ids_on_two_hosts_keep_their_watch_scopes_distinct() {
        let queue = EventQueue::new();
        let host_a = scope(1, "host-a", "session-1");
        queue.begin_watch(&host_a);
        queue.push_watch(&host_a, message("message-a", "content from host a"));

        // Same session id, authorized second Host: replacement drops host A's
        // queued message even though the session id is identical.
        let host_b = scope(2, "host-b", "session-1");
        queue.begin_watch(&host_b);
        queue.push_watch(&host_a, message("late-a", "late content from host a"));
        // Even a scope with the active generation but another Host is rejected.
        let forged = scope(2, "host-a", "session-1");
        queue.push_watch(&forged, message("forged", "forged content"));
        queue.push_watch(&host_b, message("message-b", "content from host b"));

        let events = payloads(queue.poll(Duration::ZERO));
        assert_eq!(
            events
                .iter()
                .filter_map(|event| match event {
                    ConversationEvent::Message { message, .. } => Some(message.message_id.as_str()),
                    _ => None,
                })
                .collect::<Vec<_>>(),
            ["message-b"]
        );
    }

    #[test]
    fn validation_rejects_empty_oversized_and_control_values() {
        assert!(validate_id("").is_err());
        assert!(validate_id(&"a".repeat(MAX_ID_BYTES + 1)).is_err());
        assert!(validate_id("a\u{0}b").is_err());
        assert!(validate_id("session-1").is_ok());
        assert!(validate_text(" ").is_err());
        assert!(validate_text(&"x".repeat(MAX_TEXT_BYTES + 1)).is_err());
        assert!(validate_text("hello").is_ok());
        assert!(validate_fingerprint("00").is_err());
        assert!(validate_fingerprint(&"ab".repeat(32)).is_ok());
        assert!(validate_fingerprint(&"zz".repeat(32)).is_err());
        assert!(decode_digest("00").is_err());
        assert!(decode_digest(&"ab".repeat(32)).is_ok());
    }

    #[test]
    fn delivery_choices_map_to_core_modes() {
        assert_eq!(
            DeliveryChoice::Steer.to_core(),
            whalerein_core::api::DeliveryMode::Steer
        );
        assert_eq!(
            DeliveryChoice::Queue.to_core(),
            whalerein_core::api::DeliveryMode::EnqueueAfterRun
        );
        assert_eq!(
            DeliveryChoice::Send.to_core(),
            whalerein_core::api::DeliveryMode::StartIfIdle
        );
    }

    #[test]
    fn cloud_records_map_typed_state_without_exposing_credentials() {
        use whalerein_core::api::{
            AccountHost, AccountIdentity, AccountSessionInfo, AccountSessionState,
            AccountWorkspace, PairingOutcome, SignedInAccount,
        };
        let account = CloudAccountView::from(SignedInAccount {
            account: AccountIdentity {
                id: "acct-1".into(),
                email: "user@example.test".into(),
                issuer: "https://login.whalerein.com/oidc".into(),
                subject: "subject-1".into(),
            },
            workspace: AccountWorkspace { id: "ws-1".into() },
        });
        assert_eq!(account.account_id, "acct-1");
        assert_eq!(account.email, "user@example.test");
        assert_eq!(account.issuer, "https://login.whalerein.com/oidc");
        assert_eq!(account.subject, "subject-1");
        assert_eq!(account.workspace_id, "ws-1");
        let status = CloudAccountStatusView {
            account: Some(account.clone()),
            logout_pending: true,
        };
        assert!(status.logout_pending);
        assert_eq!(status.account.as_ref().unwrap().workspace_id, "ws-1");

        let host = CloudDirectoryHostView::from(AccountHost {
            host_id: "host-1".into(),
            display_name: "Studio".into(),
            agent_count: 2,
            connected_clients: 1,
            summary_observed_at_unix_ms: 42,
            summary_stale: false,
            enrolled: true,
            online: false,
            presence: "away".into(),
            observation: "observed".into(),
            enrollment_state: "enrolled".into(),
            pairing_eligible: false,
            device_access: "granted".into(),
            route: None,
        });
        assert_eq!(host.host_id, "host-1");
        assert_eq!(host.display_name, "Studio");
        assert!(host.enrolled && !host.online);
        assert_eq!(host.enrollment_state, "enrolled");

        let session = CloudAccountSessionView::from(AccountSessionInfo {
            session_id: "sess-1".into(),
            instance_id: "ios".into(),
            expires_at: 1_780_000_000,
            state: AccountSessionState::Active,
        });
        assert_eq!(session.session_id, "sess-1");
        assert_eq!(session.instance_id, "ios");
        assert_eq!(session.state, "active");

        let connect = CloudConnectResultView::from(PairingOutcome {
            operation_id: Some("op-1".into()),
            host_id: "host-1".into(),
            device_id: "device-1".into(),
            fingerprint: "ab".repeat(32),
            access_url: "https://host-1.access.example/secret-token".into(),
            host_grant_id: Some("grant-fixture".into()),
        });
        assert_eq!(connect.operation_id.as_deref(), Some("op-1"));
        assert_eq!(connect.host_id, "host-1");
        assert_eq!(connect.device_id, "device-1");
        assert_eq!(connect.fingerprint, "ab".repeat(32));
        let rendered = format!("{account:?} {host:?} {session:?} {connect:?} {status:?}");
        for forbidden in [
            "credential",
            "revocation",
            "token",
            "secret-token",
            "code_verifier",
            "codeVerifier",
            "access_url",
            "accessUrl",
        ] {
            assert!(
                !rendered.contains(forbidden),
                "{forbidden} leaked into {rendered}"
            );
        }
    }

    #[test]
    fn cloud_auth_attempt_exposes_only_the_url_and_attempt_identity() {
        let attempt = CloudAuthAttemptView {
            url: "https://login.whalerein.com/oidc/auth?state=opaque".into(),
            attempt_id: "ab".repeat(16),
        };
        assert_eq!(attempt.attempt_id.len(), 32);
        assert!(attempt.url.starts_with("https://"));
        let rendered = format!("{attempt:?}");
        assert!(!rendered.contains("credential"));
        assert!(!rendered.contains("verifier"));
    }

    #[test]
    fn revision_has_provenance_format() {
        let revision = core_revision();
        assert!(!revision.is_empty());
        assert!(revision.starts_with("git:"), "{revision}");
        assert!(revision.contains(" core:"), "{revision}");
        assert!(revision.ends_with(CORE_VERSION), "{revision}");
        assert_eq!(revision.matches(' ').count(), 1, "{revision}");
    }
}

#[cfg(test)]
mod platform_trust_tests {
    use super::*;

    #[test]
    fn platform_trust_input_is_bounded_and_nonempty() {
        assert!(platform_trust_pem(Vec::new()).is_err());
        assert!(platform_trust_pem(vec![b'x'; MAX_CA_PEM_BYTES + 1]).is_err());
        let pem = b"-----BEGIN CERTIFICATE-----\n-----END CERTIFICATE-----\n".to_vec();
        assert_eq!(platform_trust_pem(pem.clone()).unwrap(), pem);
    }
}
