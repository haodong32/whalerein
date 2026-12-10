//! `AppController`: the one entry point every platform shell calls.
//!
//! The controller owns the stores, resolves policy, performs Core I/O through
//! [`CoreBackend`] and publishes two update channels: store snapshots for
//! structural changes and [`LiveDelta`] values for token output.

use std::collections::HashMap;
use std::sync::atomic::{AtomicI64, Ordering};
use std::sync::{Arc, Mutex};
use std::time::{Duration, SystemTime, UNIX_EPOCH};

use crate::api::{
    Cancellation, CommandHandle, CoreError, CoreResult, CreateSessionInput, DownloadOutcome,
    DownloadProgress, InputKind, ObservationInterests, PairingDecision, PairingOutcome,
    PairingPrompt, PendingQueueAction, QuestionAnswer, SendReply, SessionCapabilities,
    SessionEvent, WaitObservation, WaitReason,
};
use tokio::sync::mpsc;

use crate::app_state::action::AppAction;
use crate::app_state::backend::{AttachmentRequest, CoreBackend, SendFollowResult};
use crate::app_state::delta::LiveDelta;
use crate::app_state::error::{AppError, AppResult, ErrorCode};
use crate::app_state::observer::{
    AppEvent, AppEventReceiver, AppObserver, ObserverHub, SubscriptionHandle,
};
use crate::app_state::policy::resolve_delivery;
use crate::app_state::snapshot::{
    AppAttachmentDescriptor, AppCachedMessageEvidence, AppCommandStatus, AppDeliveryChoice,
    AppMessageRead, AppMessageReference, AppRetainedOperation, AppSendReply, AppSessionDetail,
    QuestionAnswerInput, SessionRef, StoreScope, StoreSnapshot, WaitPhase,
};
use crate::app_state::stores::conversation::core_queue_action;
use crate::app_state::stores::AppState;
use crate::app_state::timeline::item_from_message;

/// Cross-platform clock so optimistic timestamps stay deterministic in tests.
pub trait Clock: Send + Sync + 'static {
    fn now_unix_ms(&self) -> i64;
}

/// Wall clock used by production shells.
#[derive(Debug, Default)]
pub struct SystemClock;

impl Clock for SystemClock {
    fn now_unix_ms(&self) -> i64 {
        SystemTime::now()
            .duration_since(UNIX_EPOCH)
            .map(|duration| duration.as_millis().min(i64::MAX as u128) as i64)
            .unwrap_or(0)
    }
}

/// Deterministic clock for scenarios and CLI replay.
#[derive(Debug)]
pub struct FixedClock {
    now: AtomicI64,
}

impl FixedClock {
    pub fn new(now_unix_ms: i64) -> Self {
        Self {
            now: AtomicI64::new(now_unix_ms),
        }
    }

    pub fn set(&self, now_unix_ms: i64) {
        self.now.store(now_unix_ms, Ordering::SeqCst);
    }

    pub fn advance(&self, delta_ms: i64) {
        self.now.fetch_add(delta_ms, Ordering::SeqCst);
    }
}

impl Clock for FixedClock {
    fn now_unix_ms(&self) -> i64 {
        self.now.load(Ordering::SeqCst)
    }
}

struct Observation {
    task: tokio::task::JoinHandle<()>,
}

/// One in-flight Standalone pairing attempt.
struct PairingAttempt {
    /// Feeds the synchronous Core decision callback. `None` once answered.
    decision: Option<mpsc::UnboundedSender<PairingDecision>>,
    task: tokio::task::JoinHandle<()>,
}

/// Generation-fenced pairing runtime shared by every controller clone.
#[derive(Default)]
struct PairingRuntime {
    generation: u64,
    attempt: Option<PairingAttempt>,
}

#[derive(Debug, Clone, Copy, PartialEq, Eq)]
enum ForgetMode {
    Device,
    LocalOnly,
}

/// State shared by every clone of the controller handle.
struct Shared {
    backend: Arc<dyn CoreBackend>,
    state: Mutex<AppState>,
    hub: ObserverHub,
    clock: Arc<dyn Clock>,
    observation: Mutex<Option<Observation>>,
    host_monitor: Mutex<Option<tokio::task::JoinHandle<()>>>,
    pairing: Mutex<PairingRuntime>,
    downloads: Mutex<HashMap<String, Cancellation>>,
    /// Wakes `AttachmentTransfer` waiters on every transfer transition.
    attachment_changed: tokio::sync::Notify,
    wait_task: Mutex<Option<tokio::task::JoinHandle<()>>>,
    scenario: Option<String>,
}

const SCOPES: [StoreScope; 6] = [
    StoreScope::Shell,
    StoreScope::SessionList,
    StoreScope::Conversation,
    StoreScope::SessionManagement,
    StoreScope::Attachments,
    StoreScope::Diagnostics,
];

impl Shared {
    fn mutate<T>(&self, change: impl FnOnce(&mut AppState) -> T) -> (T, Vec<StoreSnapshot>) {
        let mut state = self.state.lock().expect("app state");
        let before: Vec<u64> = SCOPES
            .iter()
            .map(|scope| crate::app_state::stores::revision_of(&state, *scope))
            .collect();
        let value = change(&mut state);
        let mut snapshots = Vec::new();
        for (index, scope) in SCOPES.iter().enumerate() {
            if crate::app_state::stores::revision_of(&state, *scope) != before[index] {
                snapshots.push(state.snapshot(*scope));
            }
        }
        (value, snapshots)
    }

    fn publish(&self, snapshots: Vec<StoreSnapshot>, deltas: Vec<LiveDelta>) {
        let mut events: Vec<AppEvent> = snapshots.into_iter().map(AppEvent::Snapshot).collect();
        events.extend(deltas.into_iter().map(AppEvent::Delta));
        self.hub.publish(&events);
    }

    fn update(&self, change: impl FnOnce(&mut AppState)) {
        let (_, snapshots) = self.mutate(change);
        self.publish(snapshots, Vec::new());
    }

    fn apply_event(&self, event: SessionEvent) {
        let session = SessionRef::new(
            event.session.host_id.clone(),
            event.session.session_id.clone(),
        );
        let (deltas, snapshots) = self.mutate(|state| {
            if state.conversation.session() == Some(&session) {
                state.conversation.apply_event(&event)
            } else {
                Vec::new()
            }
        });
        self.publish(snapshots, deltas);
    }

    fn end_watch(&self, session: &SessionRef) {
        let (changed, snapshots) = self.mutate(|state| {
            if state.conversation.session() == Some(session) {
                state.conversation.watch_ended();
                true
            } else {
                false
            }
        });
        if changed {
            self.publish(snapshots, Vec::new());
        }
    }

    fn stop_host_monitor_task(&self) {
        if let Some(task) = self.host_monitor.lock().expect("host monitor").take() {
            task.abort();
        }
    }

    fn stop_observation(&self) {
        let mut observation = self.observation.lock().expect("observation lock");
        if let Some(observation) = observation.take() {
            observation.task.abort();
        }
    }

    /// Abandon the attempt without publishing a result. Used by shutdown and by
    /// identity resets, whose own transition publishes the next snapshot.
    fn abort_pairing(&self) {
        let mut runtime = self.pairing.lock().expect("pairing");
        runtime.generation += 1;
        if let Some(attempt) = runtime.attempt.take() {
            if let Some(decision) = attempt.decision {
                let _ = decision.send(PairingDecision::reject());
            }
            attempt.task.abort();
        }
    }

    /// Publish one confirmed prompt while its attempt generation is current.
    fn apply_pairing_prompt(
        &self,
        generation: u64,
        prompt: PairingPrompt,
        expires_at_unix_ms: i64,
    ) {
        let runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation {
            return;
        }
        self.update(|state| {
            state
                .shell
                .apply_pairing_prompt(crate::app_state::snapshot::AppPairingPrompt {
                    host_id: prompt.host_id,
                    access_url: prompt.access_url,
                    fingerprint: prompt.fingerprint,
                    fingerprint_display: prompt.fingerprint_display,
                    display_name: prompt.display_name,
                    os_family: prompt.os_family,
                    expires_at_unix_ms,
                })
        });
    }

    /// Send one rejection to a prompt that is still waiting for a decision.
    fn reject_pairing_decision(&self, generation: u64) -> bool {
        let mut runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation {
            return false;
        }
        let Some(attempt) = runtime.attempt.as_mut() else {
            return false;
        };
        match attempt.decision.take() {
            Some(decision) => {
                let _ = decision.send(PairingDecision::reject());
                true
            }
            None => false,
        }
    }

    /// Settle the attempt and publish its terminal outcome.
    fn finish_pairing(&self, generation: u64, timed_out: bool, result: CoreResult<PairingOutcome>) {
        let mut runtime = self.pairing.lock().expect("pairing");
        if runtime.generation != generation || runtime.attempt.take().is_none() {
            return;
        }
        runtime.generation += 1;
        let outcome = match result {
            Ok(outcome) => crate::app_state::snapshot::AppPairingOutcome {
                host_id: Some(outcome.host_id),
                code: None,
            },
            Err(error) => crate::app_state::snapshot::AppPairingOutcome {
                host_id: None,
                code: Some(if timed_out {
                    ErrorCode::Timeout.as_str().to_owned()
                } else {
                    error.code().to_owned()
                }),
            },
        };
        self.update(|state| state.shell.finish_pairing(outcome));
    }
}

/// Handle to the cross-platform application state machine.
#[derive(Clone)]
pub struct AppController {
    shared: Arc<Shared>,
}

impl AppController {
    /// Construct a controller over one backend.
    pub fn new(backend: Arc<dyn CoreBackend>) -> Self {
        Self::with_parts(backend, Arc::new(SystemClock), None)
    }

    pub fn with_clock(self, clock: Arc<dyn Clock>) -> Self {
        Self {
            shared: Arc::new(Shared {
                backend: Arc::clone(&self.shared.backend),
                state: Mutex::new(AppState::default()),
                hub: ObserverHub::new(),
                clock,
                observation: Mutex::new(None),
                host_monitor: Mutex::new(None),
                pairing: Mutex::new(PairingRuntime::default()),
                downloads: Mutex::new(HashMap::new()),
                attachment_changed: tokio::sync::Notify::new(),
                wait_task: Mutex::new(None),
                scenario: self.shared.scenario.clone(),
            }),
        }
    }

    pub(crate) fn with_parts(
        backend: Arc<dyn CoreBackend>,
        clock: Arc<dyn Clock>,
        scenario: Option<String>,
    ) -> Self {
        Self {
            shared: Arc::new(Shared {
                backend,
                state: Mutex::new(AppState::default()),
                hub: ObserverHub::new(),
                clock,
                observation: Mutex::new(None),
                host_monitor: Mutex::new(None),
                pairing: Mutex::new(PairingRuntime::default()),
                downloads: Mutex::new(HashMap::new()),
                attachment_changed: tokio::sync::Notify::new(),
                wait_task: Mutex::new(None),
                scenario,
            }),
        }
    }

    /// Scenario identity for `for_scenario` controllers.
    pub fn scenario_id(&self) -> Option<&str> {
        self.shared.scenario.as_deref()
    }

    /// Immutable snapshot of one store scope.
    pub fn snapshot(&self, scope: StoreScope) -> StoreSnapshot {
        let state = self.shared.state.lock().expect("app state");
        state.snapshot(scope)
    }

    /// Register a platform observer.
    pub fn subscribe(&self, observer: Arc<dyn AppObserver>) -> SubscriptionHandle {
        self.shared.hub.register(observer)
    }

    pub fn unsubscribe(&self, handle: SubscriptionHandle) -> bool {
        self.shared.hub.unregister(handle)
    }

    /// Rust event stream carrying the same events as the observer callbacks.
    pub fn subscribe_events(&self) -> AppEventReceiver {
        self.shared.hub.subscribe()
    }

    /// Apply one state transition without publishing. Reserved for scenario
    /// seeding, where the initial snapshot is published by the caller.
    pub(crate) fn update_state(&self, change: impl FnOnce(&mut AppState)) {
        self.shared.update(change);
    }

    /// Current clock value, exposed for deterministic CLI output.
    pub fn now_unix_ms(&self) -> i64 {
        self.shared.clock.now_unix_ms()
    }

    /// Stop the active observation. Called by shells when the scene ends.
    pub fn shutdown(&self) {
        self.shared.stop_observation();
        self.shared.stop_host_monitor_task();
        self.shared.abort_pairing();
        let backend = Arc::clone(&self.shared.backend);
        if let Ok(handle) = tokio::runtime::Handle::try_current() {
            handle.spawn(async move {
                let _ = backend.stop_host_monitor().await;
            });
        }
        self.cancel_wait();
    }

    async fn wait_for_quiescence(&self, timeout_ms: u64) -> AppResult<()> {
        if timeout_ms == 0 {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let session = self.session()?;
        self.cancel_wait();
        self.shared
            .update(|state| state.conversation.begin_wait(None));
        let shared = Arc::clone(&self.shared);
        let key = session.key();
        let task = tokio::spawn(async move {
            let result = shared.backend.wait_for_quiescence(&key, timeout_ms).await;
            let phase = wait_phase(result);
            shared.update(|state| state.conversation.finish_wait(phase));
        });
        *self.shared.wait_task.lock().expect("wait task") = Some(task);
        Ok(())
    }

    fn cancel_wait(&self) {
        if let Some(task) = self.shared.wait_task.lock().expect("wait task").take() {
            task.abort();
            self.shared
                .update(|state| state.conversation.finish_wait(WaitPhase::Cancelled));
        }
    }

    fn session(&self) -> AppResult<SessionRef> {
        let state = self.shared.state.lock().expect("app state");
        state
            .conversation
            .session()
            .cloned()
            .ok_or_else(|| AppError::new(ErrorCode::NotOpen))
    }

    fn capabilities(&self) -> (Option<SessionCapabilities>, bool) {
        let state = self.shared.state.lock().expect("app state");
        (
            state.conversation.capabilities().cloned(),
            state.conversation.running(),
        )
    }

    /// Execute one user intent.
    pub async fn dispatch(&self, action: AppAction) -> AppResult<()> {
        match action {
            AppAction::RefreshShell => self.refresh_shell().await,
            AppAction::ConnectHost { host_id } => self.connect_host(&host_id).await,
            AppAction::DisconnectHost { host_id } => {
                self.shared.backend.disconnect_host(&host_id);
                self.shared.update(|state| {
                    state.shell.set_active_host(None);
                });
                Ok(())
            }
            AppAction::SetActiveHost { host_id } => {
                self.shared
                    .update(|state| state.shell.set_active_host(host_id));
                Ok(())
            }
            AppAction::SelectDefaultHost { host_id } => self.select_default_host(&host_id).await,
            AppAction::StartHostMonitor { host_ids } => self.start_host_monitor(host_ids).await,
            AppAction::StopHostMonitor => self.stop_host_monitor().await,
            AppAction::ForgetDevice => self.forget_identity(ForgetMode::Device).await,
            AppAction::ForgetLocalDevice => self.forget_identity(ForgetMode::LocalOnly).await,
            AppAction::RevokeDevice => self.revoke_device().await,
            AppAction::RevokeCloudHost { host_id } => self.revoke_cloud_host(&host_id).await,
            AppAction::PairingStart { invitation } => self.pairing_start(&invitation).await,
            AppAction::PairingDecide {
                approved,
                expected_fingerprint,
            } => {
                self.pairing_decide(approved, expected_fingerprint.as_deref())
                    .await
            }
            AppAction::PairingCancel => self.pairing_cancel(),
            AppAction::CloudAuthStart { environment } => {
                self.cloud_auth_start(false, &environment).await
            }
            AppAction::CloudAuthStartAndroid { environment } => {
                self.cloud_auth_start(true, &environment).await
            }
            AppAction::CloudAuthRecover => self.cloud_auth_recover().await,
            AppAction::CloudAuthComplete { callback_url } => {
                self.cloud_auth_complete(&callback_url).await
            }
            AppAction::CloudAuthCancel => self.cloud_auth_cancel().await,
            AppAction::RefreshCloudAccount => self.refresh_cloud_account().await,
            AppAction::CloudSignOut => self.cloud_sign_out().await,
            AppAction::CloudAccountSessions => self.cloud_account_sessions().await,
            AppAction::CloudRevokeSession { session_id } => {
                self.cloud_revoke_session(Some(&session_id)).await
            }
            AppAction::CloudRevokeAllSessions => self.cloud_revoke_session(None).await,
            AppAction::CloudDirectory => self.cloud_directory().await,
            AppAction::ConnectCloud { host_id } => self.connect_cloud(&host_id).await,
            AppAction::LoadSessions { host_id } => self.load_sessions(&host_id).await,
            AppAction::SearchSessions { query } => {
                self.shared
                    .update(|state| state.session_list.set_query(&query));
                Ok(())
            }
            AppAction::SetShowsArchived { shows_archived } => {
                self.shared
                    .update(|state| state.session_list.set_shows_archived(shows_archived));
                Ok(())
            }
            AppAction::AttachSession { session } => {
                self.shared
                    .update(|state| state.conversation.attach(&session));
                Ok(())
            }
            AppAction::OpenConversation { session } => self.open_conversation(&session).await,
            AppAction::CloseConversation => {
                self.shared.stop_observation();
                self.shared.update(|state| state.conversation.close());
                Ok(())
            }
            AppAction::LoadOlderHistory => self.load_older_history().await,
            AppAction::LoadCachedHistory => self.load_cached_history().await,
            AppAction::SetDelivery { delivery } => self.set_delivery(delivery),
            AppAction::LoadDraft { session } => self.load_draft(&session).await,
            AppAction::SaveDraft { session, text } => self.save_draft(&session, &text).await,
            AppAction::ClearDraft { session } => self.clear_draft(&session).await,
            AppAction::SendMessage { text, delivery } => self.send_message(&text, delivery).await,
            AppAction::Interrupt => self.interrupt().await,
            AppAction::RefreshCommand => self.refresh_command().await,
            AppAction::RecoverSend => self.recover_send().await,
            AppAction::RetryContentRead => self.retry_content_read().await,
            AppAction::RecoverRetainedSend {
                operation_id,
                follow,
            } => self.recover_retained_send(&operation_id, follow).await,
            AppAction::ReadHistoryMessage { reference } => {
                self.read_history_message(reference).await
            }
            AppAction::WaitForQuiescence { timeout_ms } => {
                self.wait_for_quiescence(timeout_ms).await
            }
            AppAction::CancelWait => {
                self.cancel_wait();
                Ok(())
            }
            AppAction::RefreshQueue => self.refresh_queue().await,
            AppAction::QueueAction {
                item_id,
                action,
                text,
            } => self.queue_action(&item_id, action, text.as_deref()).await,
            AppAction::Approve { approval_id } => self.resolve_approval(&approval_id, true).await,
            AppAction::Reject { approval_id } => self.resolve_approval(&approval_id, false).await,
            AppAction::AnswerQuestions { batch_id, answers } => {
                self.answer_questions(&batch_id, answers).await
            }
            AppAction::LoadModelCatalog => self.load_model_catalog().await,
            AppAction::LoadSessionDetails { session } => self.load_session_details(&session).await,
            AppAction::LoadSessionAgents { host_id } => self.load_session_agents(&host_id).await,
            AppAction::LoadSessionCreateAgents { host_id } => {
                self.load_session_create_agents(&host_id).await
            }
            AppAction::LoadSessionCreateSupport { host_id } => {
                self.load_session_create_support(&host_id).await
            }
            AppAction::LoadHostModelCatalog {
                host_id,
                instance_id,
            } => {
                self.load_host_model_catalog(&host_id, instance_id.as_deref())
                    .await
            }
            AppAction::LoadSessionModelCatalog { session } => {
                self.load_session_model_catalog(&session).await
            }
            AppAction::LoadSessionModel { session } => self.load_session_model(&session).await,
            AppAction::ReadSessionModel => self.read_session_model().await,
            AppAction::SelectModel {
                provider,
                model,
                effort,
            } => {
                self.select_model(&provider, &model, effort.as_deref())
                    .await
            }
            AppAction::SelectModelAt {
                session,
                provider,
                model,
                effort,
            } => {
                self.shared.update(|state| {
                    state
                        .session_management
                        .set_scope(&session.host_id, Some(&session.session_id));
                });
                self.select_model_at(&session, &provider, &model, effort.as_deref())
                    .await
            }
            AppAction::ClearStaleCatalog => {
                self.shared
                    .update(|state| state.session_management.clear_stale());
                Ok(())
            }
            AppAction::CreateSession { host_id, request } => {
                self.create_session(&host_id, request).await
            }
            AppAction::ForkSession => self.fork_session().await,
            AppAction::ForkSessionAt { session } => self.fork_session_at(&session).await,
            AppAction::DescribeAttachment {
                session,
                attachment_ref,
            } => self.describe_attachment(&session, &attachment_ref).await,
            AppAction::BeginAttachmentDownload {
                session,
                attachment_ref,
                destination,
                file_name,
                overwrite,
                media_type,
                name,
            } => self.begin_attachment_download(
                &session,
                &attachment_ref,
                destination,
                file_name,
                overwrite,
                &media_type,
                &name,
            ),
            AppAction::AttachmentTransfer {
                attachment_ref,
                timeout_ms,
            } => self.attachment_transfer(&attachment_ref, timeout_ms).await,
            AppAction::CancelAttachment { attachment_ref } => {
                self.cancel_attachment(&attachment_ref);
                Ok(())
            }
            AppAction::RecordAttachmentExport {
                attachment_ref,
                outcome,
            } => {
                self.shared.update(|state| {
                    state.attachments.record_export(&attachment_ref, outcome);
                });
                Ok(())
            }
            AppAction::LoadRetainedOperations => self.load_retained_operations().await,
            AppAction::RecoverPendingCommand { operation_id } => {
                self.recover_pending_command(&operation_id).await
            }
            AppAction::LoadDiagnostics => self.load_diagnostics().await,
            AppAction::RefreshDiagnostics => self.refresh_diagnostics().await,
            AppAction::ClearDiagnostics => self.clear_diagnostics().await,
            AppAction::ExportDiagnostics { path } => self.export_diagnostics(&path).await,
            AppAction::LoadCachedMessageCount { session } => {
                self.load_cached_message_count(&session).await
            }
        }
    }

    async fn refresh_shell(&self) -> AppResult<()> {
        self.shared.update(|state| state.shell.begin_load());
        match self.shared.backend.load_shell().await {
            Ok(status) => {
                self.shared.update(|state| state.shell.apply(status));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| state.shell.fail(error.clone()));
                Err(error)
            }
        }
    }

    async fn connect_host(&self, host_id: &str) -> AppResult<()> {
        match self.shared.backend.connect_host(host_id).await {
            Ok(_) => {
                self.shared.update(|state| {
                    state.shell.set_active_host(Some(host_id.to_owned()));
                });
                self.refresh_shell().await
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    async fn select_default_host(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .backend
            .select_default_host(host_id)
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            state.shell.set_default_host(Some(host_id.to_owned()));
            state.shell.set_active_host(Some(host_id.to_owned()));
        });
        self.refresh_shell().await
    }

    async fn start_host_monitor(&self, host_ids: Vec<String>) -> AppResult<()> {
        let mut hosts = Vec::new();
        for host_id in host_ids {
            if !host_id.is_empty() && !hosts.contains(&host_id) {
                hosts.push(host_id);
            }
        }
        self.shared.stop_host_monitor_task();
        if hosts.is_empty() {
            return Ok(());
        }
        let mut subscription = self
            .shared
            .backend
            .start_host_monitor(hosts)
            .await
            .map_err(AppError::from)?;
        let shared = Arc::clone(&self.shared);
        let task = tokio::spawn(async move {
            while let Some(snapshot) = subscription.changes.recv().await {
                shared.update(|state| state.shell.apply_connection(snapshot));
            }
        });
        *self.shared.host_monitor.lock().expect("host monitor") = Some(task);
        Ok(())
    }

    async fn stop_host_monitor(&self) -> AppResult<()> {
        self.shared.stop_host_monitor_task();
        self.shared
            .backend
            .stop_host_monitor()
            .await
            .map_err(AppError::from)
    }

    async fn forget_identity(&self, mode: ForgetMode) -> AppResult<()> {
        self.shared.abort_pairing();
        match mode {
            ForgetMode::Device => self.shared.backend.forget_device().await,
            ForgetMode::LocalOnly => self.shared.backend.forget_local_device().await,
        }
        .map_err(AppError::from)?;
        self.shared.update(|state| state.shell.reset_identity());
        self.refresh_shell().await
    }

    async fn revoke_device(&self) -> AppResult<()> {
        self.shared.abort_pairing();
        self.shared
            .backend
            .revoke_device()
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| state.shell.reset_identity());
        self.refresh_shell().await
    }

    async fn revoke_cloud_host(&self, host_id: &str) -> AppResult<()> {
        let state = match self.shared.backend.revoke_cloud_host(host_id).await {
            Ok(state) => state,
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_REVOKE,
                    error.clone(),
                );
                return Err(error);
            }
        };
        self.shared
            .update(|app| app.shell.set_last_revocation(Some(state)));
        self.refresh_shell().await
    }

    /// Start one Standalone pairing attempt.
    ///
    /// Dispatch returns as soon as the attempt is running and publishes the
    /// shell transition; the confirmed prompt arrives later through the shell
    /// projection because Core's decision callback is synchronous.
    async fn pairing_start(&self, invitation: &str) -> AppResult<()> {
        crate::app_state::policy::validate_invitation(invitation)?;
        let invitation = invitation.to_owned();
        let clock = Arc::clone(&self.shared.clock);
        let shared = Arc::clone(&self.shared);
        let mut runtime = self.shared.pairing.lock().expect("pairing");
        if runtime.attempt.is_some() {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        runtime.generation += 1;
        let generation = runtime.generation;
        let (prompt_sender, mut prompts) = mpsc::unbounded_channel();
        let (decision_sender, decisions) = mpsc::unbounded_channel();
        self.shared.update(|state| state.shell.begin_pairing());
        let task = tokio::spawn(async move {
            let backend = Arc::clone(&shared.backend);
            let attempt = backend.pair_standalone(&invitation, prompt_sender, decisions);
            tokio::pin!(attempt);
            let prompt_deadline = tokio::time::Instant::now()
                + Duration::from_millis(crate::app_state::policy::PAIRING_PROMPT_TIMEOUT_MS);
            let mut prompt_open = true;
            let mut decision_deadline: Option<tokio::time::Instant> = None;
            let mut timed_out = false;
            let result = loop {
                tokio::select! {
                    prompt = prompts.recv(), if prompt_open => {
                        match prompt {
                            Some(prompt) => {
                                let expires_at =
                                    crate::app_state::policy::pairing_prompt_expiry(
                                        clock.now_unix_ms(),
                                    );
                                shared.apply_pairing_prompt(generation, prompt, expires_at);
                                decision_deadline = Some(
                                    tokio::time::Instant::now()
                                        + Duration::from_millis(
                                            crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS,
                                        ),
                                );
                            }
                            None => prompt_open = false,
                        }
                    }
                    _ = tokio::time::sleep_until(prompt_deadline),
                        if prompt_open && decision_deadline.is_none() =>
                    {
                        // No prompt inside the documented window: fence the
                        // attempt so an immediate retry is not a conflict.
                        timed_out = true;
                        break Err(CoreError::Timeout);
                    }
                    _ = async {
                        match decision_deadline {
                            Some(deadline) => tokio::time::sleep_until(deadline).await,
                            None => std::future::pending::<()>().await,
                        }
                    } => {
                        // The user did not answer in time; reject through the
                        // same channel PairingDecide uses so Core releases the
                        // synchronous callback.
                        timed_out = shared.reject_pairing_decision(generation);
                        decision_deadline = None;
                    }
                    result = &mut attempt => break result,
                }
            };
            shared.finish_pairing(generation, timed_out, result);
        });
        runtime.attempt = Some(PairingAttempt {
            decision: Some(decision_sender),
            task,
        });
        Ok(())
    }

    /// Answer the pending pairing prompt.
    async fn pairing_decide(
        &self,
        approved: bool,
        expected_fingerprint: Option<&str>,
    ) -> AppResult<()> {
        if let Some(expected) = expected_fingerprint {
            crate::app_state::policy::validate_pairing_fingerprint(expected)?;
        }
        let decision = if approved {
            expected_fingerprint
                .map(PairingDecision::expect)
                .unwrap_or_else(PairingDecision::approve)
        } else {
            PairingDecision::reject()
        };
        let sender = {
            let mut runtime = self.shared.pairing.lock().expect("pairing");
            runtime
                .attempt
                .as_mut()
                .and_then(|attempt| attempt.decision.take())
        };
        let Some(sender) = sender else {
            return Err(AppError::new(ErrorCode::Conflict));
        };
        sender
            .send(decision)
            .map_err(|_| AppError::new(ErrorCode::Conflict))
    }

    /// Reject the pending prompt and abort the attempt.
    fn pairing_cancel(&self) -> AppResult<()> {
        let mut runtime = self.shared.pairing.lock().expect("pairing");
        let Some(attempt) = runtime.attempt.take() else {
            return Ok(());
        };
        runtime.generation += 1;
        if let Some(decision) = attempt.decision {
            let _ = decision.send(PairingDecision::reject());
        }
        attempt.task.abort();
        drop(runtime);
        self.shared.update(|state| {
            state
                .shell
                .finish_pairing(crate::app_state::snapshot::AppPairingOutcome {
                    host_id: None,
                    code: Some(ErrorCode::Cancelled.as_str().to_owned()),
                })
        });
        Ok(())
    }

    async fn cloud_auth_start(&self, android: bool, environment: &str) -> AppResult<()> {
        if environment.len() > 64 || environment.chars().any(char::is_control) {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let platform = if android { "android" } else { "ios" };
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_AUTH));
        });
        let result = if android {
            self.shared
                .backend
                .cloud_auth_start_android(environment)
                .await
        } else {
            self.shared.backend.cloud_auth_start().await
        };
        match result {
            Ok(attempt) => {
                let environment = environment.to_owned();
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| {
                        cloud.attempt(platform, &environment, attempt);
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_auth_recover(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_AUTH));
        });
        match self.shared.backend.cloud_auth_recover().await {
            Ok(account) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| {
                        cloud.attempt_cleared();
                        cloud.account(account);
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_auth_complete(&self, callback_url: &str) -> AppResult<()> {
        if callback_url.is_empty() || callback_url.len() > 8192 {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_AUTH));
        });
        match self.shared.backend.cloud_auth_complete(callback_url).await {
            Ok(account) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| {
                        cloud.attempt_cleared();
                        cloud.account(account);
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| cloud.attempt_cleared());
                });
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_auth_cancel(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_AUTH));
        });
        match self.shared.backend.cloud_auth_cancel().await {
            Ok(()) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| cloud.attempt_cleared());
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_AUTH,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn refresh_cloud_account(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_ACCOUNT));
        });
        match self.shared.backend.refresh_cloud_account().await {
            Ok(account) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| cloud.account(account));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                if matches!(
                    error.code,
                    ErrorCode::Unauthorized
                        | ErrorCode::AuthenticationRequired
                        | ErrorCode::AuthorizationExpired
                ) {
                    // A revoked or expired session has no retained account; the
                    // shell must show the sign-in state plus the failure.
                    self.shared.update(|state| {
                        state.shell.cloud_mutate(|cloud| cloud.signed_out(true));
                    });
                }
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_ACCOUNT,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_sign_out(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_SIGNOUT));
        });
        match self.shared.backend.cloud_sign_out().await {
            Ok(confirmed) => {
                self.shared.update(|state| {
                    state
                        .shell
                        .cloud_mutate(|cloud| cloud.signed_out(!confirmed));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_SIGNOUT,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_account_sessions(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_SESSIONS));
        });
        match self.shared.backend.cloud_account_sessions().await {
            Ok(sessions) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| cloud.sessions(sessions));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_SESSIONS,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_revoke_session(&self, session_id: Option<&str>) -> AppResult<()> {
        if let Some(session_id) = session_id {
            if session_id.is_empty()
                || session_id.len() > 512
                || session_id.chars().any(char::is_control)
            {
                return Err(AppError::new(ErrorCode::InvalidInput));
            }
        }
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.begin(crate::app_state::stores::cloud::SCOPE_REVOKE));
        });
        let result = match session_id {
            Some(session_id) => self.shared.backend.cloud_revoke_session(session_id).await,
            None => self.shared.backend.cloud_revoke_all_sessions().await,
        };
        match result {
            Ok(state_name) => {
                let session_id = session_id.map(str::to_owned);
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| {
                        cloud.revoked(&state_name, session_id.as_deref());
                    });
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_REVOKE,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn cloud_directory(&self) -> AppResult<()> {
        self.shared.update(|state| {
            state.shell.cloud_mutate(|cloud| {
                cloud.begin(crate::app_state::stores::cloud::SCOPE_DIRECTORY)
            });
        });
        match self.shared.backend.cloud_directory().await {
            Ok(hosts) => {
                self.shared.update(|state| {
                    state.shell.cloud_mutate(|cloud| cloud.directory(hosts));
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.apply_cloud_failure(
                    crate::app_state::stores::cloud::SCOPE_DIRECTORY,
                    error.clone(),
                );
                Err(error)
            }
        }
    }

    async fn connect_cloud(&self, host_id: &str) -> AppResult<()> {
        if host_id.is_empty() || host_id.len() > 512 || host_id.chars().any(char::is_control) {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.connect_started(host_id));
        });
        let outcome = match self.shared.backend.connect_cloud(host_id).await {
            Ok(outcome) => outcome,
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state
                        .shell
                        .cloud_mutate(|cloud| cloud.connect_failed(error.clone()))
                });
                return Err(error);
            }
        };
        self.shared.update(|state| {
            state
                .shell
                .cloud_mutate(|cloud| cloud.connect_finished(outcome));
        });
        // Connecting grants directory visibility; refresh it so the caller sees
        // the confirmed enrollment without a second user action.
        if let Ok(hosts) = self.shared.backend.cloud_directory().await {
            self.shared.update(|state| {
                state.shell.cloud_mutate(|cloud| cloud.directory(hosts));
            });
        }
        Ok(())
    }

    fn apply_cloud_failure(&self, scope: &str, error: AppError) {
        self.shared.update(|state| {
            state.shell.cloud_mutate(|cloud| cloud.fail(scope, error));
        });
    }

    async fn load_draft(&self, session: &SessionRef) -> AppResult<()> {
        let text = self
            .shared
            .backend
            .load_draft(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if state.conversation.session() == Some(session) {
                state.conversation.set_draft(text);
            }
        });
        Ok(())
    }

    async fn save_draft(&self, session: &SessionRef, text: &str) -> AppResult<()> {
        if text.len() > crate::drafts::MAX_DRAFT_BYTES {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        self.shared
            .backend
            .save_draft(&session.key(), text)
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if state.conversation.session() == Some(session) {
                state.conversation.set_draft(Some(text.to_owned()));
            }
        });
        Ok(())
    }

    async fn clear_draft(&self, session: &SessionRef) -> AppResult<()> {
        self.shared
            .backend
            .clear_draft(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            if state.conversation.session() == Some(session) {
                state.conversation.clear_draft();
            }
        });
        Ok(())
    }

    /// Read one persisted draft without projecting it into the open
    /// conversation. Used for auxiliary draft slots such as a pending send.
    pub async fn read_draft(&self, session: &SessionRef) -> AppResult<Option<String>> {
        self.shared
            .backend
            .load_draft(&session.key())
            .await
            .map_err(AppError::from)
    }

    async fn load_sessions(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .update(|state| state.session_list.begin_load(host_id));
        match self.shared.backend.load_sessions(host_id).await {
            Ok(list) => {
                self.shared
                    .update(|state| state.session_list.apply(host_id, &list));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_list.fail(error.clone()));
                Err(error)
            }
        }
    }

    async fn open_conversation(&self, session: &SessionRef) -> AppResult<()> {
        self.shared.stop_observation();
        self.shared.update(|state| state.conversation.open(session));
        let key = session.key();
        let capabilities = self
            .shared
            .backend
            .load_session_capabilities(&key)
            .await
            .ok()
            .flatten();
        self.shared.update(|state| {
            state.conversation.apply_capabilities(capabilities, false);
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
        });
        let interests = ObservationInterests::both();
        match self.shared.backend.observe(&key, interests).await {
            Ok(subscription) => {
                let shared = Arc::clone(&self.shared);
                let watched = session.clone();
                let mut events = subscription.events;
                let task = tokio::spawn(async move {
                    while let Some(event) = events.recv().await {
                        shared.apply_event(event);
                    }
                    shared.end_watch(&watched);
                });
                let mut observation = self.shared.observation.lock().expect("observation lock");
                *observation = Some(Observation { task });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.open_failed(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_older_history(&self) -> AppResult<()> {
        let session = self.session()?;
        let continuation = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.history_continuation()
        };
        self.shared
            .update(|state| state.conversation.begin_older_history());
        match self
            .shared
            .backend
            .load_history(&session.key(), continuation)
            .await
        {
            Ok(page) => {
                self.shared
                    .update(|state| state.conversation.apply_older_page(&page));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.fail_older_history(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_cached_history(&self) -> AppResult<()> {
        let session = self.session()?;
        let messages = self
            .shared
            .backend
            .load_cached_history(&session.key())
            .await
            .map_err(AppError::from)?;
        let Some(messages) = messages.filter(|messages| !messages.is_empty()) else {
            let error = AppError::new(ErrorCode::NotFound);
            self.shared
                .mutate(|state| state.conversation.fail_cached_history(error.clone()));
            return Err(error);
        };
        self.shared
            .update(|state| state.conversation.apply_cached_history(&messages));
        Ok(())
    }

    /// Recover the ambiguous send by its original operation identity.
    async fn recover_send(&self) -> AppResult<()> {
        let session = self.session()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        if view.status != AppCommandStatus::Uncertain {
            return Ok(());
        }
        let Some(operation_id) = view.request_id.or(view.command_id) else {
            return Ok(());
        };
        let Some(result) = self
            .shared
            .backend
            .recover_send(&session.key(), &operation_id)
            .await
            .map_err(AppError::from)?
        else {
            return Ok(());
        };
        self.apply_send_follow(&session, result)
    }

    /// Retry only the reply-content read for a settled send.
    async fn retry_content_read(&self) -> AppResult<()> {
        let session = self.session()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        if view.reply_error.is_none() {
            return Ok(());
        }
        let Some(operation_id) = view.request_id.or(view.command_id) else {
            return Ok(());
        };
        let Some(result) = self
            .shared
            .backend
            .recover_send(&session.key(), &operation_id)
            .await
            .map_err(AppError::from)?
        else {
            return Ok(());
        };
        self.apply_send_follow(&session, result)
    }

    /// Recover one retained send under its original identity.
    ///
    /// This path never resubmits. It updates the shell journal so Settings can
    /// read the result and, when the send belongs to the open conversation,
    /// applies the receipt and exact reply there too.
    async fn recover_retained_send(&self, operation_id: &str, follow: bool) -> AppResult<()> {
        if operation_id.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let result = self
            .shared
            .backend
            .recover_retained_send(operation_id, follow)
            .await
            .map_err(AppError::from)?
            .ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        let session = SessionRef::new(
            result.session.host_id.clone(),
            result.session.session_id.clone(),
        );
        let view = AppRetainedOperation {
            operation_id: result.operation_id.clone(),
            kind: "send".to_owned(),
            host_id: Some(session.host_id.clone()),
            session_id: Some(session.session_id.clone()),
            status: result
                .receipt
                .as_ref()
                .map(|receipt| {
                    crate::app_state::policy::operation_status_name(receipt.status).to_owned()
                })
                .unwrap_or_else(|| "submitted".to_owned()),
            receipt: result
                .receipt
                .as_ref()
                .map(crate::app_state::stores::conversation::command_view),
            reply: result.reply.as_ref().map(send_reply_view),
            content: result
                .message
                .as_ref()
                .map(|message| item_from_message(message, None)),
            read_error: result.read_error.clone(),
        };
        let open = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.session() == Some(&session)
        };
        self.shared
            .update(|state| state.shell.apply_operation(view));
        if open {
            self.apply_send_follow(&session, result)
        } else {
            Ok(())
        }
    }

    /// Read one exact committed message by its scoped reference.
    ///
    /// The result is retained in the shell and, when it belongs to the open
    /// conversation, inserted into that timeline. A read failure never falls
    /// back to a different message.
    async fn read_history_message(&self, reference: AppMessageReference) -> AppResult<()> {
        let core_reference = reference
            .to_core()
            .map_err(|()| AppError::new(ErrorCode::InvalidInput))?;
        let result = self
            .shared
            .backend
            .read_history_message(&core_reference)
            .await;
        match result {
            Ok(message) => {
                let item = item_from_message(&message, None);
                let open = {
                    let state = self.shared.state.lock().expect("app state");
                    state.conversation.session() == Some(&reference.session)
                };
                self.shared.update(|state| {
                    state.shell.apply_message_read(AppMessageRead {
                        reference: reference.clone(),
                        message: Some(item.clone()),
                        error: None,
                    });
                    if open {
                        state.conversation.apply_recovered_reply(&message);
                    }
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state.shell.apply_message_read(AppMessageRead {
                        reference,
                        message: None,
                        error: Some(error.clone()),
                    });
                });
                Err(error)
            }
        }
    }

    /// Apply one recovered receipt plus its exact reply content, if readable.
    fn apply_send_follow(&self, session: &SessionRef, result: SendFollowResult) -> AppResult<()> {
        let ((status, command_id, message_id), snapshots) = self.shared.mutate(|state| {
            if let Some(receipt) = result.receipt.as_ref() {
                state.conversation.apply_command_receipt(receipt);
            }
            if let Some(message) = result.message.as_ref() {
                state.conversation.apply_recovered_reply(message);
            } else if let Some(error) = result.read_error.clone() {
                state.conversation.set_reply_error(error);
            }
            let command = state.conversation.command_view().clone();
            (
                state.conversation.command_status(),
                command.command_id,
                command.message_id,
            )
        });
        self.shared.publish(
            snapshots,
            vec![LiveDelta::CommandSettled {
                session: session.clone(),
                status,
                command_id,
                message_id,
            }],
        );
        Ok(())
    }

    fn set_delivery(&self, delivery: AppDeliveryChoice) -> AppResult<()> {
        let (capabilities, running) = self.capabilities();
        resolve_delivery(delivery, capabilities.as_ref(), running)?;
        self.shared.update(|state| {
            state.conversation.set_delivery(delivery);
        });
        Ok(())
    }

    async fn send_message(&self, text: &str, delivery: AppDeliveryChoice) -> AppResult<()> {
        let session = self.session()?;
        if text.trim().is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let (capabilities, running) = self.capabilities();
        let delivery = resolve_delivery(delivery, capabilities.as_ref(), running)?;
        let now = self.shared.clock.now_unix_ms();
        let client_id = self.shared.mutate_mut(|state| {
            state.conversation.set_delivery(delivery);
            state.conversation.begin_send(text, now, delivery)
        });
        match self
            .shared
            .backend
            .send_message(&session.key(), text, delivery.core_mode())
            .await
        {
            Ok(handle) => {
                let (status, snapshots) = self.shared.mutate(|state| {
                    state.conversation.apply_send_receipt(&client_id, &handle);
                    state.conversation.command_status()
                });
                self.shared.publish(
                    snapshots,
                    vec![LiveDelta::CommandSettled {
                        session,
                        status,
                        command_id: Some(handle.command_id.clone()),
                        message_id: handle.message_id.clone(),
                    }],
                );
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                let (_, snapshots) = self
                    .shared
                    .mutate(|state| state.conversation.fail_send(&client_id, &error));
                self.shared.publish(snapshots, Vec::new());
                Err(error)
            }
        }
    }

    async fn refresh_command(&self) -> AppResult<()> {
        let session = self.session()?;
        let view = self
            .shared
            .mutate(|state| state.conversation.command_view().clone())
            .0;
        let command_id = view.command_id;
        if view.status != AppCommandStatus::Uncertain {
            return Ok(());
        }
        let Some(command_id) = command_id else {
            return Ok(());
        };
        let handle = self
            .shared
            .backend
            .refresh_command(&session.key(), &command_id)
            .await
            .map_err(AppError::from)?;
        let Some(handle) = handle else {
            return Ok(());
        };
        let (status, snapshots) = self.shared.mutate(|state| {
            state.conversation.apply_command_receipt(&handle);
            state.conversation.command_status()
        });
        self.shared.publish(
            snapshots,
            vec![LiveDelta::CommandSettled {
                session,
                status,
                command_id: Some(handle.command_id),
                message_id: handle.message_id,
            }],
        );
        Ok(())
    }

    async fn interrupt(&self) -> AppResult<()> {
        let session = self.session()?;
        self.shared
            .update(|state| state.conversation.begin_interrupt());
        match self.shared.backend.interrupt(&session.key()).await {
            Ok(handle) => {
                self.apply_command(&session, &handle);
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.fail_command(&error));
                Err(error)
            }
        }
    }

    fn apply_command(&self, session: &SessionRef, handle: &CommandHandle) {
        let (status, snapshots) = self.shared.mutate(|state| {
            state.conversation.apply_command_receipt(handle);
            state.conversation.command_status()
        });
        self.shared.publish(
            snapshots,
            vec![LiveDelta::CommandSettled {
                session: session.clone(),
                status,
                command_id: Some(handle.command_id.clone()),
                message_id: handle.message_id.clone(),
            }],
        );
    }

    async fn refresh_queue(&self) -> AppResult<()> {
        let session = self.session()?;
        self.shared.update(|state| state.conversation.begin_queue());
        match self.shared.backend.load_queue(&session.key()).await {
            Ok(queue) => {
                self.shared
                    .update(|state| state.conversation.apply_queue(&queue));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.fail_queue(error.clone()));
                Err(error)
            }
        }
    }

    async fn queue_action(
        &self,
        item_id: &str,
        action: crate::app_state::snapshot::QueueItemAction,
        text: Option<&str>,
    ) -> AppResult<()> {
        let session = self.session()?;
        if !self
            .shared
            .state
            .lock()
            .expect("app state")
            .conversation
            .queue_available()
        {
            return Err(AppError::new(ErrorCode::Unsupported));
        }
        let action = core_queue_action(action);
        if matches!(action, PendingQueueAction::Edit) && text.is_none() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        match self
            .shared
            .backend
            .mutate_queue(&session.key(), item_id, action, text.unwrap_or_default())
            .await
        {
            Ok(handle) => {
                self.apply_command(&session, &handle);
                self.refresh_queue().await
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.fail_queue(error.clone()));
                Err(error)
            }
        }
    }

    async fn resolve_approval(&self, approval_id: &str, approve: bool) -> AppResult<()> {
        let session = self.session()?;
        let approval = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.approval(approval_id).cloned()
        };
        let approval = approval.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if !approval
            .state
            .eq_ignore_ascii_case("APPROVAL_STATE_PENDING")
        {
            return Err(AppError::new(ErrorCode::Conflict));
        }
        match self
            .shared
            .backend
            .resolve_approval(
                &session.host_id,
                approval_id,
                approve,
                &approval.digest,
                approval.version,
            )
            .await
        {
            Ok(handle) => {
                let (status, snapshots) = self.shared.mutate(|state| {
                    state.conversation.remove_approval(approval_id);
                    state.conversation.apply_command_receipt(&handle);
                    state.conversation.command_status()
                });
                self.shared.publish(
                    snapshots,
                    vec![LiveDelta::CommandSettled {
                        session,
                        status,
                        command_id: Some(handle.command_id.clone()),
                        message_id: None,
                    }],
                );
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    async fn answer_questions(
        &self,
        batch_id: &str,
        answers: Vec<QuestionAnswerInput>,
    ) -> AppResult<()> {
        let session = self.session()?;
        let batch = {
            let state = self.shared.state.lock().expect("app state");
            state.conversation.question_batch(batch_id)
        };
        let batch = batch.ok_or_else(|| AppError::new(ErrorCode::NotFound))?;
        if !batch
            .phase_value()
            .is_some_and(|phase| phase.is_answerable())
        {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let answers: Vec<QuestionAnswer> = answers
            .into_iter()
            .map(|answer| QuestionAnswer {
                id: answer.id,
                selected: answer.selected,
                custom: answer.custom,
            })
            .collect();
        match self
            .shared
            .backend
            .answer_questions(&session.key(), &batch, answers)
            .await
        {
            Ok(handle) => {
                self.apply_command(&session, &handle);
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.conversation.fail_command(&error));
                Err(error)
            }
        }
    }

    async fn load_model_catalog(&self) -> AppResult<()> {
        let session = self.session()?;
        self.shared.update(|state| {
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            state.session_management.begin_catalog();
        });
        let key = session.key();
        match self.shared.backend.load_model_catalog(&key).await {
            Ok(catalog) => {
                self.shared
                    .update(|state| state.session_management.apply_catalog(catalog));
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_catalog(error.clone()));
                return Err(error);
            }
        }
        if let Ok(model) = self.shared.backend.read_session_model(&key).await {
            self.shared
                .update(|state| state.session_management.apply_session_model(model));
        }
        Ok(())
    }

    async fn read_session_model(&self) -> AppResult<()> {
        let session = self.session()?;
        self.load_session_model(&session).await
    }

    async fn load_session_model(&self, session: &SessionRef) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            state.session_management.begin_session_model();
        });
        match self.shared.backend.read_session_model(&session.key()).await {
            Ok(model) => {
                self.shared
                    .update(|state| state.session_management.apply_session_model(model));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_session_model(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_session_details(&self, session: &SessionRef) -> AppResult<()> {
        self.shared
            .update(|state| state.session_management.begin_details(session));
        match self
            .shared
            .backend
            .load_session_details(&session.key())
            .await
        {
            Ok(summary) => {
                let detail = AppSessionDetail::from_summary(&session.host_id, summary);
                self.shared
                    .update(|state| state.session_management.apply_details(detail));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_details(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_session_agents(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .update(|state| state.session_management.begin_agents(host_id));
        match self.shared.backend.load_session_agents(host_id).await {
            Ok(agents) => {
                let agents = agents.into_iter().map(Into::into).collect();
                self.shared
                    .update(|state| state.session_management.apply_agents(host_id, agents));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_agents(host_id, error.clone()));
                Err(error)
            }
        }
    }

    async fn load_session_create_agents(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .update(|state| state.session_management.begin_agents(host_id));
        match self
            .shared
            .backend
            .load_session_create_agents(host_id)
            .await
        {
            Ok(agents) => {
                let agents = agents.into_iter().map(Into::into).collect();
                self.shared
                    .update(|state| state.session_management.apply_agents(host_id, agents));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_agents(host_id, error.clone()));
                Err(error)
            }
        }
    }

    async fn load_session_create_support(&self, host_id: &str) -> AppResult<()> {
        self.shared
            .update(|state| state.session_management.begin_create_support(host_id));
        match self.shared.backend.session_create_supported(host_id).await {
            Ok(supported) => {
                self.shared.update(|state| {
                    state
                        .session_management
                        .apply_create_support(host_id, supported)
                });
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared.update(|state| {
                    state
                        .session_management
                        .fail_create_support(host_id, error.clone())
                });
                Err(error)
            }
        }
    }

    async fn load_host_model_catalog(
        &self,
        host_id: &str,
        instance_id: Option<&str>,
    ) -> AppResult<()> {
        self.shared.update(|state| {
            let scoped = state.session_management.snapshot().session;
            if !scoped
                .as_ref()
                .is_some_and(|session| session.host_id == host_id)
            {
                state.session_management.set_scope(host_id, None);
            }
            state.session_management.begin_catalog();
        });
        match self
            .shared
            .backend
            .load_host_model_catalog(host_id, instance_id)
            .await
        {
            Ok(catalog) => {
                self.shared
                    .update(|state| state.session_management.apply_catalog(catalog));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_catalog(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_session_model_catalog(&self, session: &SessionRef) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
            state.session_management.begin_catalog();
        });
        match self
            .shared
            .backend
            .load_session_model_catalog(&session.key())
            .await
        {
            Ok(catalog) => {
                self.shared
                    .update(|state| state.session_management.apply_catalog(catalog));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_catalog(error.clone()));
                Err(error)
            }
        }
    }

    async fn select_model(
        &self,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> AppResult<()> {
        let session = self.session()?;
        self.select_model_at(&session, provider, model, effort)
            .await
    }

    async fn select_model_at(
        &self,
        session: &SessionRef,
        provider: &str,
        model: &str,
        effort: Option<&str>,
    ) -> AppResult<()> {
        let choice = crate::api::ModelChoice {
            provider: provider.to_owned(),
            model: model.to_owned(),
            effort: effort.map(str::to_owned),
        };
        let contained = {
            let state = self.shared.state.lock().expect("app state");
            state.session_management.contains(&choice)
        };
        if !contained {
            self.shared
                .update(|state| state.session_management.begin_selection(&choice, false));
            return Err(AppError::new(ErrorCode::StaleCatalog));
        }
        self.shared
            .update(|state| state.session_management.begin_selection(&choice, true));
        match self
            .shared
            .backend
            .select_session_model(&session.key(), provider, model, effort)
            .await
        {
            Ok(handle) => {
                self.shared
                    .update(|state| state.session_management.apply_selection_receipt(&handle));
                if let Ok(model) = self.shared.backend.read_session_model(&session.key()).await {
                    self.shared
                        .update(|state| state.session_management.apply_session_model(model));
                }
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_selection(error.clone()));
                Err(error)
            }
        }
    }

    async fn create_session(
        &self,
        host_id: &str,
        request: crate::app_state::snapshot::SessionCreateRequest,
    ) -> AppResult<()> {
        self.shared.update(|state| {
            state.session_management.set_scope(host_id, None);
            state.session_management.begin_create();
        });
        let input = CreateSessionInput {
            cwd: request.cwd,
            workspace_id: request.workspace_id,
            agent_preset: request.agent_preset,
            preferred_session_id: request.preferred_session_id,
        };
        match self
            .shared
            .backend
            .create_session(host_id, input, request.instance_id.as_deref())
            .await
        {
            Ok(handle) => {
                self.shared
                    .update(|state| state.session_management.apply_create(&handle));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_create(error.clone()));
                Err(error)
            }
        }
    }

    async fn fork_session(&self) -> AppResult<()> {
        let session = self.session()?;
        self.shared
            .update(|state| state.session_management.begin_fork());
        match self.shared.backend.fork_session(&session.key()).await {
            Ok(outcome) => {
                self.shared
                    .update(|state| state.session_management.apply_fork(&outcome));
                self.load_fork_child(&session.host_id).await;
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_fork(error.clone()));
                Err(error)
            }
        }
    }

    async fn fork_session_at(&self, session: &SessionRef) -> AppResult<()> {
        self.shared.update(|state| {
            state
                .session_management
                .set_scope(&session.host_id, Some(&session.session_id));
        });
        self.shared
            .update(|state| state.session_management.begin_fork());
        match self.shared.backend.fork_session(&session.key()).await {
            Ok(outcome) => {
                self.shared
                    .update(|state| state.session_management.apply_fork(&outcome));
                self.load_fork_child(&session.host_id).await;
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.session_management.fail_fork(error.clone()));
                Err(error)
            }
        }
    }

    /// Read the confirmed child after a fork. A failure keeps the fork result.
    async fn load_fork_child(&self, host_id: &str) {
        let child = {
            let state = self.shared.state.lock().expect("app state");
            state.session_management.snapshot().fork.child_session_id
        };
        let Some(child_id) = child else {
            return;
        };
        let child = SessionRef::new(host_id, child_id);
        match self.shared.backend.load_session_details(&child.key()).await {
            Ok(summary) => {
                let detail = AppSessionDetail::from_summary(host_id, summary);
                self.shared
                    .update(|state| state.session_management.apply_fork_child(detail));
            }
            Err(error) => {
                self.shared.update(|state| {
                    state
                        .session_management
                        .fail_fork_child(AppError::from(error))
                });
            }
        }
    }

    #[allow(clippy::too_many_arguments)]
    fn begin_attachment_download(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
        destination: String,
        file_name: Option<String>,
        overwrite: bool,
        media_type: &str,
        name: &str,
    ) -> AppResult<()> {
        let started = self.shared.mutate(|state| {
            state
                .attachments
                .begin_download(session, attachment_ref, name, media_type)
        });
        let (started, snapshots) = started;
        self.shared.publish(snapshots, Vec::new());
        if !started {
            return Ok(());
        }
        let cancellation = Cancellation::new();
        self.shared
            .downloads
            .lock()
            .expect("download lock")
            .insert(attachment_ref.to_owned(), cancellation.clone());
        let request = AttachmentRequest {
            key: session.key(),
            reference: attachment_ref.to_owned(),
            destination,
            file_name,
            overwrite,
        };
        let shared = Arc::clone(&self.shared);
        let attachment_ref = attachment_ref.to_owned();
        tokio::spawn(async move {
            let (sender, mut receiver) = mpsc::unbounded_channel::<DownloadProgress>();
            let forward_shared = Arc::clone(&shared);
            let forward_ref = attachment_ref.clone();
            let forwarder = tokio::spawn(async move {
                while let Some(progress) = receiver.recv().await {
                    forward_shared.apply_attachment_progress(&forward_ref, progress);
                }
            });
            let result = shared
                .backend
                .download_attachment(request, sender, cancellation)
                .await;
            forwarder.await.ok();
            shared.finish_download(&attachment_ref, result);
        });
        Ok(())
    }

    /// Wait until one transfer is terminal or the caller's budget expires.
    async fn attachment_transfer(&self, attachment_ref: &str, timeout_ms: u64) -> AppResult<()> {
        const MAX_WAIT_MS: u64 = 30_000;
        if attachment_ref.is_empty() || timeout_ms > MAX_WAIT_MS {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let transfer_state = {
            let state = self.shared.state.lock().expect("app state");
            state
                .attachments
                .get(attachment_ref)
                .map(|transfer| transfer.state)
        };
        let Some(mut current) = transfer_state else {
            return Err(AppError::new(ErrorCode::NotFound));
        };
        if !matches!(
            current,
            crate::app_state::snapshot::TransferState::Queued
                | crate::app_state::snapshot::TransferState::Running
        ) {
            return Ok(());
        }
        let deadline = tokio::time::Instant::now() + Duration::from_millis(timeout_ms);
        loop {
            current = {
                let state = self.shared.state.lock().expect("app state");
                match state.attachments.get(attachment_ref) {
                    Some(transfer) => transfer.state,
                    None => return Err(AppError::new(ErrorCode::NotFound)),
                }
            };
            if !matches!(
                current,
                crate::app_state::snapshot::TransferState::Queued
                    | crate::app_state::snapshot::TransferState::Running
            ) {
                return Ok(());
            }
            let now = tokio::time::Instant::now();
            if now >= deadline {
                return Ok(());
            }
            if tokio::time::timeout_at(deadline, self.shared.attachment_changed.notified())
                .await
                .is_err()
            {
                return Ok(());
            }
        }
    }

    async fn describe_attachment(
        &self,
        session: &SessionRef,
        attachment_ref: &str,
    ) -> AppResult<()> {
        if attachment_ref.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        let known = {
            let state = self.shared.state.lock().expect("app state");
            state
                .attachments
                .descriptor(session, attachment_ref)
                .is_some()
        };
        if known {
            return Ok(());
        }
        match self
            .shared
            .backend
            .describe_attachment(&session.key(), attachment_ref)
            .await
        {
            Ok(descriptor) => {
                let view = AppAttachmentDescriptor {
                    session: session.clone(),
                    attachment_ref: attachment_ref.to_owned(),
                    name: descriptor.name,
                    media_type: descriptor.media_type,
                    size: descriptor.size,
                    available: descriptor.available,
                };
                self.shared
                    .update(|state| state.attachments.remember_descriptor(view));
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    async fn load_retained_operations(&self) -> AppResult<()> {
        match self.shared.backend.load_retained_operations().await {
            Ok(operations) => {
                self.shared
                    .update(|state| state.shell.apply_retained_operations(operations));
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    async fn recover_pending_command(&self, operation_id: &str) -> AppResult<()> {
        if operation_id.is_empty() {
            return Err(AppError::new(ErrorCode::InvalidInput));
        }
        match self
            .shared
            .backend
            .recover_pending_command(operation_id)
            .await
        {
            Ok(operation) => {
                self.shared
                    .update(|state| state.shell.apply_recovered_operation(operation));
                Ok(())
            }
            Err(error) => Err(AppError::from(error)),
        }
    }

    fn cancel_attachment(&self, attachment_ref: &str) {
        if let Some(cancellation) = self
            .shared
            .downloads
            .lock()
            .expect("download lock")
            .get(attachment_ref)
            .cloned()
        {
            cancellation.cancel();
        }
        self.shared.update(|state| {
            state.attachments.cancel(attachment_ref);
        });
    }

    async fn load_diagnostics(&self) -> AppResult<()> {
        match self.shared.backend.load_diagnostics().await {
            Ok(capture) => {
                self.shared
                    .update(|state| state.diagnostics.apply(&capture));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail(error.clone()));
                Err(error)
            }
        }
    }

    async fn refresh_diagnostics(&self) -> AppResult<()> {
        self.shared
            .update(|state| state.diagnostics.begin_refresh());
        match self.shared.backend.refresh_diagnostics().await {
            Ok(capture) => {
                self.shared
                    .update(|state| state.diagnostics.apply(&capture));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail(error.clone()));
                Err(error)
            }
        }
    }

    async fn load_cached_message_count(&self, session: &SessionRef) -> AppResult<()> {
        let count = self
            .shared
            .backend
            .load_cached_message_count(&session.key())
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| {
            state.shell.apply_cached_message(AppCachedMessageEvidence {
                session: session.clone(),
                count,
            })
        });
        Ok(())
    }

    async fn clear_diagnostics(&self) -> AppResult<()> {
        self.shared
            .backend
            .clear_diagnostics()
            .await
            .map_err(AppError::from)?;
        self.shared.update(|state| state.diagnostics.clear());
        Ok(())
    }

    async fn export_diagnostics(&self, path: &str) -> AppResult<()> {
        match self.shared.backend.export_diagnostics(path).await {
            Ok(manifest) => {
                self.shared
                    .update(|state| state.diagnostics.apply_export(&manifest));
                Ok(())
            }
            Err(error) => {
                let error = AppError::from(error);
                self.shared
                    .update(|state| state.diagnostics.fail_export(error.clone()));
                Err(error)
            }
        }
    }
}

/// Map Core's proof-backed reply onto the snapshot vocabulary.
fn send_reply_view(reply: &SendReply) -> AppSendReply {
    match reply {
        SendReply::Pending => AppSendReply::Pending,
        SendReply::Committed { reference } => AppSendReply::Committed {
            reference: AppMessageReference::from_core(reference),
        },
        SendReply::InputRequired {
            kinds,
            operation,
            session,
        } => AppSendReply::InputRequired {
            kinds: kinds
                .iter()
                .map(|kind| {
                    match kind {
                        InputKind::Approval => "approval",
                        InputKind::Question => "question",
                        InputKind::Other => "other",
                    }
                    .to_owned()
                })
                .collect(),
            operation: operation.clone(),
            session: SessionRef::new(session.host_id.clone(), session.session_id.clone()),
        },
        SendReply::Uncertain => AppSendReply::Uncertain,
    }
}

impl Shared {
    fn mutate_mut<T>(&self, change: impl FnOnce(&mut AppState) -> T) -> T {
        let (value, snapshots) = self.mutate(change);
        self.publish(snapshots, Vec::new());
        value
    }

    fn apply_attachment_progress(&self, attachment_ref: &str, progress: DownloadProgress) {
        let (transfer, snapshots) = self.mutate(|state| {
            if !state.attachments.is_active(attachment_ref) {
                return None;
            }
            state
                .attachments
                .progress(attachment_ref, progress.received, progress.total);
            state.attachments.get(attachment_ref).cloned()
        });
        if let Some(transfer) = transfer {
            self.attachment_changed.notify_one();
            self.publish(
                snapshots,
                vec![LiveDelta::TransferProgress {
                    attachment_ref: attachment_ref.to_owned(),
                    received: transfer.received,
                    total: transfer.total,
                    state: transfer.state,
                }],
            );
        }
    }

    fn finish_download(
        &self,
        attachment_ref: &str,
        result: crate::api::CoreResult<DownloadOutcome>,
    ) {
        self.downloads
            .lock()
            .expect("download lock")
            .remove(attachment_ref);
        let (state_after, snapshots) = self.mutate(|state| match result {
            Ok(outcome) => {
                state.attachments.complete(attachment_ref, &outcome);
                state.attachments.get(attachment_ref).cloned()
            }
            Err(error) => {
                let app_error = AppError::from(error);
                if app_error.code == ErrorCode::Cancelled {
                    state.attachments.cancel(attachment_ref);
                } else {
                    state.attachments.fail(attachment_ref, app_error);
                }
                state.attachments.get(attachment_ref).cloned()
            }
        });
        if let Some(transfer) = state_after {
            self.attachment_changed.notify_one();
            self.publish(
                snapshots,
                vec![LiveDelta::TransferProgress {
                    attachment_ref: attachment_ref.to_owned(),
                    received: transfer.received,
                    total: transfer.total,
                    state: transfer.state,
                }],
            );
        }
    }
}

fn wait_phase(result: crate::api::CoreResult<WaitObservation>) -> WaitPhase {
    match result {
        Ok(observation) => match observation.reason {
            WaitReason::Idle => WaitPhase::Quiescent,
            WaitReason::Timeout => WaitPhase::TimedOut,
            WaitReason::InputRequired => {
                if observation
                    .state
                    .pending_input
                    .contains(&InputKind::Approval)
                {
                    WaitPhase::ApprovalInput
                } else if observation
                    .state
                    .pending_input
                    .contains(&InputKind::Question)
                {
                    WaitPhase::QuestionInput
                } else {
                    WaitPhase::Quiescent
                }
            }
        },
        Err(crate::api::CoreError::Timeout) => WaitPhase::TimedOut,
        Err(_) => WaitPhase::Failed,
    }
}

#[cfg(test)]
mod tests {
    use super::*;
    use crate::app_state::backend::CoreBackend;
    use crate::app_state::scenario::{scenario_attempt, ScenarioBackend};
    use crate::app_state::snapshot::{
        AppExportOutcome, ConversationSnapshot, CreateSessionView, ItemRole, ItemState, LoadStatus,
        MutationStatus, QueueItemAction, ShellSnapshot, TransferState,
    };
    use crate::conversation::ViewUpdate;
    use std::time::Duration;

    fn all(controller: &AppController) -> crate::app_state::snapshot::AllStoresSnapshot {
        match controller.snapshot(StoreScope::All) {
            StoreSnapshot::All(snapshot) => snapshot,
            other => panic!("unexpected snapshot {other:?}"),
        }
    }

    fn conversation(controller: &AppController) -> ConversationSnapshot {
        all(controller).conversation
    }

    fn shell(controller: &AppController) -> ShellSnapshot {
        all(controller).shell
    }

    fn pairing(controller: &AppController) -> crate::app_state::snapshot::PairingSnapshot {
        shell(controller).pairing
    }

    /// Wait for a pairing projection without advancing virtual time.
    async fn wait_pairing(
        controller: &AppController,
        predicate: impl Fn(&crate::app_state::snapshot::PairingSnapshot) -> bool,
    ) -> crate::app_state::snapshot::PairingSnapshot {
        for _ in 0..10_000 {
            let snapshot = pairing(controller);
            if predicate(&snapshot) {
                return snapshot;
            }
            tokio::task::yield_now().await;
        }
        panic!("pairing state did not settle: {:?}", pairing(controller));
    }

    async fn wait_until(controller: &AppController, predicate: impl Fn(&AppController) -> bool) {
        for _ in 0..400 {
            if predicate(controller) {
                return;
            }
            tokio::time::sleep(Duration::from_millis(5)).await;
        }
        panic!("condition was not met before the deadline");
    }

    fn scenario_controller_with_behavior(
        id: &str,
        behavior: crate::app_state::scenario::ScenarioBehavior,
    ) -> AppController {
        let scenario = crate::app_state::scenario::scenario_by_id(id).expect("scenario");
        let backend = Arc::new(ScenarioBackend::new_with_behavior(
            scenario.clone(),
            behavior,
        ));
        let controller = AppController::with_parts(
            backend,
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(id.to_owned()),
        );
        controller.seed(&scenario);
        controller
    }

    fn scenario_controller(id: &str) -> (AppController, Arc<ScenarioBackend>) {
        let scenario = crate::app_state::scenario::scenario_by_id(id).expect("scenario");
        let backend = Arc::new(ScenarioBackend::new(scenario.clone()));
        let controller = AppController::with_parts(
            backend.clone(),
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            Some(id.to_owned()),
        );
        controller.seed(&scenario);
        (controller, backend)
    }

    #[tokio::test]
    async fn scenario_seeds_every_store_before_the_first_dispatch() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        assert_eq!(controller.scenario_id(), Some("conversation.idle-ready"));
        let snapshot = all(&controller);
        assert_eq!(
            snapshot.shell.auth,
            crate::app_state::snapshot::AuthState::Paired
        );
        assert_eq!(snapshot.shell.hosts.len(), 1);
        assert_eq!(snapshot.session_list.rows.len(), 2);
        assert_eq!(snapshot.conversation.timeline.len(), 2);
        assert_eq!(snapshot.conversation.approvals.len(), 1);
        assert_eq!(snapshot.conversation.questions.batches.len(), 1);
        assert!(snapshot.conversation.composer.can_send);
        assert_eq!(
            snapshot.conversation.delivery.selected,
            Some(AppDeliveryChoice::Queue)
        );
        let management = snapshot.session_management;
        assert!(management.catalog.is_some());
        assert_eq!(
            management
                .picker
                .expect("picker")
                .effective
                .expect("badge")
                .effort
                .as_deref(),
            Some("high")
        );
        assert_eq!(controller.now_unix_ms(), 1_700_000_500_000);
    }

    #[test]
    fn unknown_scenarios_report_a_stable_code() {
        let error = AppController::for_scenario("nope").err().expect("error");
        assert_eq!(error.code, ErrorCode::UnknownScenario);
    }

    #[tokio::test]
    async fn observer_receives_structural_snapshots() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        let seen = Arc::new(Mutex::new(Vec::new()));
        let sink = Arc::clone(&seen);
        let handle = controller.subscribe(Arc::new(move |event: AppEvent| {
            sink.lock().expect("seen").push(event);
        }));
        controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect("refresh");
        let events = seen.lock().expect("seen");
        assert!(events
            .iter()
            .any(|event| matches!(event, AppEvent::Snapshot(StoreSnapshot::Shell(_)))));
        drop(events);
        assert!(controller.unsubscribe(handle));
    }

    #[tokio::test]
    async fn forking_an_explicit_session_reports_the_child() {
        let (controller, _) = scenario_controller("sessions.multi-workspace");
        controller
            .dispatch(AppAction::ForkSessionAt {
                session: SessionRef::new("host-local", "session-a"),
            })
            .await
            .expect("fork");
        wait_until(&controller, |controller| {
            all(controller).session_management.fork.status == MutationStatus::Confirmed
        })
        .await;
        let fork = all(&controller).session_management.fork;
        assert_eq!(fork.child_session_id.as_deref(), Some("session-a-fork"));
    }

    #[tokio::test]
    async fn attaching_a_session_enables_auxiliary_reads_without_observing() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close");
        controller
            .dispatch(AppAction::AttachSession {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("attach");
        let snapshot = conversation(&controller);
        assert_eq!(
            snapshot
                .session
                .as_ref()
                .map(|session| session.session_id.as_str()),
            Some("session-idle")
        );
        assert_eq!(snapshot.status, LoadStatus::Idle);
        controller
            .dispatch(AppAction::RefreshQueue)
            .await
            .expect("queue");
    }

    #[tokio::test]
    async fn waiting_for_quiescence_publishes_the_terminal_phase() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::WaitForQuiescence { timeout_ms: 5_000 })
            .await
            .expect("wait");
        wait_until(&controller, |controller| {
            conversation(controller).wait.phase == WaitPhase::Quiescent
        })
        .await;
    }

    #[tokio::test]
    async fn cancelling_an_active_wait_reports_it() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::WaitForQuiescence { timeout_ms: 5_000 })
            .await
            .expect("wait");
        controller
            .dispatch(AppAction::CancelWait)
            .await
            .expect("cancel");
        let snapshot = conversation(&controller);
        assert!(matches!(
            snapshot.wait.phase,
            WaitPhase::Cancelled | WaitPhase::Quiescent
        ));
    }

    #[test]
    fn wait_phase_maps_input_required_kinds() {
        use crate::api::{InputKind, WaitObservation, WaitReason, WaitState};
        let observation = |kind: InputKind| {
            Ok(WaitObservation {
                session_id: "session".into(),
                reason: WaitReason::InputRequired,
                state: WaitState {
                    active: true,
                    running: true,
                    queue_available: false,
                    pending_input: vec![kind],
                },
            })
        };
        assert_eq!(
            wait_phase(observation(InputKind::Approval)),
            WaitPhase::ApprovalInput
        );
        assert_eq!(
            wait_phase(observation(InputKind::Question)),
            WaitPhase::QuestionInput
        );
        assert_eq!(
            wait_phase(Err(crate::api::CoreError::Timeout)),
            WaitPhase::TimedOut
        );
    }

    #[tokio::test]
    async fn opening_a_conversation_streams_history_and_state() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close");
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-idle"),
            })
            .await
            .expect("open");
        wait_until(&controller, |controller| {
            conversation(controller).timeline.len() == 2
                && conversation(controller).status == LoadStatus::Ready
        })
        .await;
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.approvals.len(), 1);
        assert_eq!(snapshot.questions.batches.len(), 1);
        assert!(snapshot.watch.live);
        assert!(!snapshot.composer.can_interrupt);
    }

    #[tokio::test]
    async fn sending_reconciles_the_optimistic_bubble() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::SendMessage {
                text: "Ship it".to_owned(),
                delivery: AppDeliveryChoice::Queue,
            })
            .await
            .expect("send");
        let snapshot = conversation(&controller);
        let last = snapshot.timeline.last().expect("item");
        assert_eq!(last.role, ItemRole::User);
        assert_eq!(last.state, ItemState::Committed);
        assert!(last.item_id.starts_with("committed-"));
        assert_eq!(
            snapshot.command.status,
            crate::app_state::snapshot::AppCommandStatus::Settled
        );
        assert!(matches!(
            controller.snapshot(StoreScope::Conversation),
            StoreSnapshot::Conversation(_)
        ));
    }

    #[tokio::test]
    async fn empty_messages_and_unsupported_delivery_are_rejected() {
        let (controller, _) = scenario_controller("conversation.running-tools");
        let error = controller
            .dispatch(AppAction::SendMessage {
                text: "   ".to_owned(),
                delivery: AppDeliveryChoice::Queue,
            })
            .await
            .expect_err("empty");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        let error = controller
            .dispatch(AppAction::SetDelivery {
                delivery: AppDeliveryChoice::Send,
            })
            .await
            .expect_err("running source cannot start-if-idle");
        assert_eq!(error.code, ErrorCode::Unsupported);
        controller
            .dispatch(AppAction::SetDelivery {
                delivery: AppDeliveryChoice::Steer,
            })
            .await
            .expect("steering is supported");
        assert_eq!(
            conversation(&controller).delivery.selected,
            Some(AppDeliveryChoice::Steer)
        );
    }

    #[tokio::test]
    async fn actions_without_an_open_conversation_fail_cleanly() {
        let (controller, _) = scenario_controller("sessions.multi-workspace");
        let error = controller
            .dispatch(AppAction::SendMessage {
                text: "hello".to_owned(),
                delivery: AppDeliveryChoice::Queue,
            })
            .await
            .expect_err("no conversation");
        assert_eq!(error.code, ErrorCode::NotOpen);
        let error = controller
            .dispatch(AppAction::RefreshQueue)
            .await
            .expect_err("no conversation");
        assert_eq!(error.code, ErrorCode::NotOpen);
    }

    #[tokio::test]
    async fn live_preview_pushes_text_deltas_and_commits_a_message() {
        let (controller, backend) = scenario_controller("conversation.running-tools");
        controller
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-running"),
            })
            .await
            .expect("open");
        wait_until(&controller, |controller| {
            conversation(controller).status == LoadStatus::Ready
        })
        .await;
        let mut events = controller.subscribe_events();
        let key = crate::api::SessionKey {
            host_id: "host-local".to_owned(),
            session_id: "session-running".to_owned(),
        };
        assert!(backend.push_view_update(
            &key,
            ViewUpdate::Preview {
                attempt: scenario_attempt("attempt-1"),
                block_id: "block-1".to_owned(),
                kind: crate::conversation::BlockKind::Text,
                text: "Hello".to_owned(),
                replace: false,
                incomplete: false,
            }
        ));
        let mut saw_delta = false;
        for _ in 0..100 {
            match events.try_recv() {
                Ok(AppEvent::Delta(LiveDelta::TextDelta { chunk, .. })) => {
                    assert_eq!(chunk, "Hello");
                    saw_delta = true;
                    break;
                }
                Ok(_) => {}
                Err(_) => tokio::time::sleep(Duration::from_millis(5)).await,
            }
        }
        assert!(saw_delta, "expected a text delta");
        wait_until(&controller, |controller| {
            !conversation(controller).preview.blocks.is_empty()
        })
        .await;
        let preview = conversation(&controller).preview;
        assert_eq!(preview.attempt_id.as_deref(), Some("attempt-1"));
        assert_eq!(preview.blocks[0].text, "Hello");
    }

    #[tokio::test]
    async fn older_history_and_queue_actions_are_projected() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::LoadOlderHistory)
            .await
            .expect("older history");
        assert!(!conversation(&controller).history.loading);
        controller
            .dispatch(AppAction::RefreshQueue)
            .await
            .expect("queue");
        let snapshot = conversation(&controller);
        assert_eq!(snapshot.queue_status, LoadStatus::Ready);
        assert!(snapshot.queue.expect("queue").available);
        controller
            .dispatch(AppAction::QueueAction {
                item_id: "missing".to_owned(),
                action: QueueItemAction::Remove,
                text: None,
            })
            .await
            .expect("queue mutation");
    }

    #[tokio::test]
    async fn approvals_resolve_and_questions_answer() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::Approve {
                approval_id: "approval-1".to_owned(),
            })
            .await
            .expect("approve");
        assert!(conversation(&controller).approvals.is_empty());
        controller
            .dispatch(AppAction::AnswerQuestions {
                batch_id: "batch-1".to_owned(),
                answers: vec![QuestionAnswerInput {
                    id: "q1".to_owned(),
                    selected: vec!["Yes".to_owned()],
                    custom: None,
                }],
            })
            .await
            .expect("answer");
        let error = controller
            .dispatch(AppAction::AnswerQuestions {
                batch_id: "missing".to_owned(),
                answers: Vec::new(),
            })
            .await
            .expect_err("missing batch");
        assert_eq!(error.code, ErrorCode::NotFound);
        let error = controller
            .dispatch(AppAction::Approve {
                approval_id: "missing".to_owned(),
            })
            .await
            .expect_err("missing approval");
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn model_selection_is_policy_checked_and_applied() {
        let (controller, _) = scenario_controller("management.model-picker");
        controller
            .dispatch(AppAction::LoadModelCatalog)
            .await
            .expect("catalog");
        let picker = all(&controller).session_management.picker.expect("picker");
        assert_eq!(picker.choices.len(), 3);
        assert_eq!(
            picker.effective.expect("badge").effort.as_deref(),
            Some("high")
        );
        controller
            .dispatch(AppAction::SelectModel {
                provider: "openai".to_owned(),
                model: "gpt-5".to_owned(),
                effort: Some("low".to_owned()),
            })
            .await
            .expect("select");
        let management = all(&controller).session_management;
        assert_eq!(management.selection.status, MutationStatus::Confirmed);
        assert_eq!(
            management.selection.default_persistence.as_deref(),
            Some("persisted")
        );

        let scenario = crate::app_state::scenario::scenario_by_id("management.model-picker")
            .expect("scenario");
        let stale = AppController::with_parts(
            Arc::new(ScenarioBackend::new(scenario.clone())),
            Arc::new(FixedClock::new(scenario.now_unix_ms)),
            None,
        );
        stale
            .dispatch(AppAction::OpenConversation {
                session: SessionRef::new("host-local", "session-models"),
            })
            .await
            .expect("open");
        stale
            .dispatch(AppAction::LoadModelCatalog)
            .await
            .expect("catalog");
        let error = stale
            .dispatch(AppAction::SelectModel {
                provider: "other".to_owned(),
                model: "gpt-5".to_owned(),
                effort: None,
            })
            .await
            .expect_err("choice is not in the catalog");
        assert_eq!(error.code, ErrorCode::StaleCatalog);
        assert!(all(&stale).session_management.picker.expect("picker").stale);
        stale
            .dispatch(AppAction::ClearStaleCatalog)
            .await
            .expect("clear");
        assert!(!all(&stale).session_management.picker.expect("picker").stale);
    }

    #[tokio::test]
    async fn create_and_fork_are_projected_with_confirmed_identities() {
        let (controller, _) = scenario_controller("sessions.multi-workspace");
        controller
            .dispatch(AppAction::CreateSession {
                host_id: "host-local".to_owned(),
                request: crate::app_state::snapshot::SessionCreateRequest::default(),
            })
            .await
            .expect("create");
        let create: CreateSessionView = all(&controller).session_management.create;
        assert_eq!(create.status, MutationStatus::Confirmed);
        assert!(create
            .session_id
            .as_deref()
            .is_some_and(|id| id.starts_with("session-created-")));

        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::ForkSession)
            .await
            .expect("fork");
        let fork = all(&controller).session_management.fork;
        assert_eq!(fork.status, MutationStatus::Confirmed);
        assert_eq!(fork.child_session_id.as_deref(), Some("session-idle-fork"));
        assert_eq!(fork.working_directory.as_deref(), Some("/work/whalerein"));
        assert_eq!(
            fork.child.expect("fork child details").session_id,
            "session-idle-fork"
        );
    }

    #[tokio::test]
    async fn session_management_reads_details_agents_and_catalogs() {
        let (controller, _) = scenario_controller("management.model-picker");
        let session = SessionRef::new("host-local", "session-models");
        controller
            .dispatch(AppAction::LoadSessionDetails {
                session: session.clone(),
            })
            .await
            .expect("details");
        let management = all(&controller).session_management;
        assert_eq!(management.details_status, LoadStatus::Ready);
        let details = management.details.expect("details");
        assert_eq!(details.session_id, "session-models");
        assert_eq!(details.host_id, "host-local");
        assert!(details.can_fork);
        assert!(details.capabilities.expect("capabilities").session_fork);

        controller
            .dispatch(AppAction::LoadSessionAgents {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("agents");
        let management = all(&controller).session_management;
        assert_eq!(management.agents_status, LoadStatus::Ready);
        assert_eq!(management.agents.len(), 1);
        assert_eq!(management.agents[0].agent_id, "agent-1");
        assert_eq!(management.agents[0].availability, "online");

        controller
            .dispatch(AppAction::LoadSessionCreateAgents {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("create agents");
        assert_eq!(all(&controller).session_management.agents.len(), 1);

        controller
            .dispatch(AppAction::LoadSessionCreateSupport {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("create support");
        let management = all(&controller).session_management;
        assert!(management.create_supported_known);
        assert!(management.create_supported);
        assert!(management.can_create);

        controller
            .dispatch(AppAction::SelectModelAt {
                session: session.clone(),
                provider: "openai".to_owned(),
                model: "gpt-5".to_owned(),
                effort: Some("low".to_owned()),
            })
            .await
            .expect("select at session");
        let selection = all(&controller).session_management.selection;
        assert_eq!(selection.status, MutationStatus::Confirmed);
        assert_eq!(selection.effect_scope.as_deref(), Some("session"));
        assert!(selection.default_persistence_confirmed);
        assert!(selection.submitted);

        controller
            .dispatch(AppAction::LoadSessionModelCatalog {
                session: session.clone(),
            })
            .await
            .expect("session catalog");
        let management = all(&controller).session_management;
        assert_eq!(management.catalog_status, LoadStatus::Ready);
        assert_eq!(
            management.catalog.expect("catalog").providers[0].id,
            "openai"
        );

        controller
            .dispatch(AppAction::LoadSessionModel {
                session: session.clone(),
            })
            .await
            .expect("session model");
        let management = all(&controller).session_management;
        assert_eq!(management.session_model_status, LoadStatus::Ready);
        assert!(management.session_model.expect("model").pending_known);

        controller
            .dispatch(AppAction::LoadHostModelCatalog {
                host_id: "host-local".to_owned(),
                instance_id: None,
            })
            .await
            .expect("host catalog");
        assert_eq!(
            all(&controller)
                .session_management
                .catalog
                .expect("catalog")
                .providers
                .len(),
            1
        );
    }

    #[tokio::test]
    async fn attachment_metadata_is_described_without_fetching_bytes() {
        let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "attachment_descriptors":[{"attachment_ref":"att-9","name":"diagram.png",
            "media_type":"image/png","size":12}]
        }"#;
        let controller = AppController::for_fixture(json).expect("fixture");
        let session = SessionRef::new("studio-mac", "s-001");
        controller
            .dispatch(AppAction::DescribeAttachment {
                session: session.clone(),
                attachment_ref: "att-9".to_owned(),
            })
            .await
            .expect("describe");
        let descriptor = all(&controller)
            .attachments
            .descriptors
            .into_iter()
            .next()
            .expect("descriptor");
        assert_eq!(descriptor.attachment_ref, "att-9");
        assert_eq!(descriptor.name, "diagram.png");
        assert_eq!(descriptor.size, 12);
        assert!(descriptor.available);
        assert!(descriptor.session == session);
        // A known descriptor is reused without another metadata read.
        controller
            .dispatch(AppAction::DescribeAttachment {
                session: session.clone(),
                attachment_ref: "att-9".to_owned(),
            })
            .await
            .expect("known descriptor");
        let error = controller
            .dispatch(AppAction::DescribeAttachment {
                session,
                attachment_ref: "missing".to_owned(),
            })
            .await
            .expect_err("unknown reference");
        assert_eq!(error.code, ErrorCode::NotFound);
    }

    #[tokio::test]
    async fn retained_operations_are_listed_and_recovered_in_place() {
        let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "retained_operations":[{"operation_id":"send-1","kind":"send",
            "host_id":"studio-mac","session_id":"s-001","status":"uncertain"}],
          "pending_operations":[
            {"operation_id":"cmd-1","kind":"control","host_id":"studio-mac"},
            {"operation_id":"pair-1","kind":"pairing","host_id":"studio-mac"}
          ]
        }"#;
        let controller = AppController::for_fixture(json).expect("fixture");
        controller
            .dispatch(AppAction::LoadRetainedOperations)
            .await
            .expect("operations");
        let view = shell(&controller);
        assert_eq!(view.retained_operations.len(), 1);
        assert_eq!(view.retained_operations[0].operation_id, "send-1");
        assert_eq!(view.retained_operations[0].status, "uncertain");
        assert_eq!(view.pending_operations.len(), 2);

        controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: "cmd-1".to_owned(),
            })
            .await
            .expect("recover control");
        let view = shell(&controller);
        let recovered = view
            .pending_operations
            .iter()
            .find(|operation| operation.operation_id == "cmd-1")
            .expect("recovered control");
        assert_eq!(recovered.status, "confirmed");
        assert!(recovered.receipt.is_some());

        controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: "pair-1".to_owned(),
            })
            .await
            .expect("recover pairing");
        assert_eq!(
            shell(&controller)
                .pending_operations
                .iter()
                .find(|operation| operation.operation_id == "pair-1")
                .expect("recovered pairing")
                .status,
            "confirmed"
        );
        let error = controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: "missing".to_owned(),
            })
            .await
            .expect_err("unknown operation");
        assert_eq!(error.code, ErrorCode::NotFound);
        let error = controller
            .dispatch(AppAction::RecoverPendingCommand {
                operation_id: String::new(),
            })
            .await
            .expect_err("empty operation");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn retained_send_recovery_projects_the_reply_and_exact_content() {
        let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}],
          "retained_operations":[{"operation_id":"send-1","kind":"send",
            "host_id":"studio-mac","session_id":"s-001","status":"uncertain"}]
        }"#;
        let controller = AppController::for_fixture(json).expect("fixture");
        let session = SessionRef::new("studio-mac", "s-001");
        controller
            .dispatch(AppAction::OpenConversation {
                session: session.clone(),
            })
            .await
            .expect("open");
        controller
            .dispatch(AppAction::LoadRetainedOperations)
            .await
            .expect("operations");
        controller
            .dispatch(AppAction::RecoverRetainedSend {
                operation_id: "send-1".to_owned(),
                follow: true,
            })
            .await
            .expect("recover retained send");

        let view = shell(&controller)
            .retained_operations
            .into_iter()
            .find(|operation| operation.operation_id == "send-1")
            .expect("retained send");
        assert_eq!(view.status, "confirmed");
        assert!(view.receipt.is_some());
        assert!(matches!(
            view.reply,
            Some(crate::app_state::snapshot::AppSendReply::Committed { .. })
        ));
        assert!(view.content.is_some());
        assert!(view.read_error.is_none());
        // The open conversation receives the recovered canonical reply.
        assert!(all(&controller)
            .conversation
            .timeline
            .iter()
            .any(|item| item.item_id.contains("send-1")));

        // A status-only recovery keeps the shell entry without content.
        controller
            .dispatch(AppAction::RecoverRetainedSend {
                operation_id: "send-1".to_owned(),
                follow: false,
            })
            .await
            .expect("status-only recovery");
        let view = shell(&controller)
            .retained_operations
            .into_iter()
            .find(|operation| operation.operation_id == "send-1")
            .expect("retained send");
        assert!(view.content.is_none());
        assert!(view.reply.is_none());

        let error = controller
            .dispatch(AppAction::RecoverRetainedSend {
                operation_id: "missing".to_owned(),
                follow: true,
            })
            .await
            .expect_err("unknown send");
        assert_eq!(error.code, ErrorCode::NotFound);
        let error = controller
            .dispatch(AppAction::RecoverRetainedSend {
                operation_id: String::new(),
                follow: true,
            })
            .await
            .expect_err("empty send");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn exact_message_read_projects_content_and_rejects_a_malformed_reference() {
        let json = r#"{
          "host_id":"studio-mac","active_session":"s-001",
          "sessions":[{"session_id":"s-001","title":"t","cwd":"/w","created_at_unix_ms":1,
            "updated_at_unix_ms":2,"running":false,"agent_available":true,"blank":false,
            "parent_session_id":"","origin":"native","history_cursor":"",
            "source_capabilities":null,"queued_prompts":0,"archived":false,"instance_id":""}]
        }"#;
        let controller = AppController::for_fixture(json).expect("fixture");
        let session = SessionRef::new("studio-mac", "s-001");
        controller
            .dispatch(AppAction::OpenConversation {
                session: session.clone(),
            })
            .await
            .expect("open");
        let reference = AppMessageReference {
            session: session.clone(),
            message_id: "message-7".to_owned(),
            source_locator: "locator-1".to_owned(),
            projection_id: "projection-1".to_owned(),
        };
        controller
            .dispatch(AppAction::ReadHistoryMessage {
                reference: reference.clone(),
            })
            .await
            .expect("exact read");
        let read = shell(&controller).last_read_message.expect("read result");
        assert_eq!(read.reference.message_id, "message-7");
        assert!(read.error.is_none());
        assert!(read.message.is_some());
        assert!(all(&controller)
            .conversation
            .timeline
            .iter()
            .any(|item| item.item_id == "message-7"));

        let error = controller
            .dispatch(AppAction::ReadHistoryMessage {
                reference: AppMessageReference {
                    message_id: String::new(),
                    ..reference
                },
            })
            .await
            .expect_err("malformed reference");
        assert_eq!(error.code, ErrorCode::InvalidInput);
    }

    #[tokio::test]
    async fn cached_message_count_projects_cold_launch_evidence() {
        let controller = scenario_controller_with_behavior(
            "conversation.idle-ready",
            crate::app_state::scenario::ScenarioBehavior {
                cached_history: true,
                ..Default::default()
            },
        );
        let session = SessionRef::new("host-local", "session-idle");
        controller
            .dispatch(AppAction::LoadCachedMessageCount {
                session: session.clone(),
            })
            .await
            .expect("cache evidence");
        let evidence = shell(&controller).cached_message.expect("evidence");
        assert_eq!(evidence.session, session);
        assert!(evidence.count > 0);
    }

    #[tokio::test]
    async fn attachments_download_and_export_outcomes_are_recorded() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::BeginAttachmentDownload {
                session: SessionRef::new("host-local", "session-idle"),
                attachment_ref: "attachment-1".to_owned(),
                destination: "/tmp".to_owned(),
                file_name: Some("image.png".to_owned()),
                overwrite: false,
                media_type: "image/png".to_owned(),
                name: "image.png".to_owned(),
            })
            .await
            .expect("download");
        wait_until(&controller, |controller| {
            all(controller)
                .attachments
                .transfers
                .first()
                .is_some_and(|transfer| transfer.state == TransferState::Completed)
        })
        .await;
        let transfer = all(&controller)
            .attachments
            .transfers
            .into_iter()
            .next()
            .expect("transfer");
        assert!(transfer.verified);
        assert_eq!(transfer.local_path.as_deref(), Some("/tmp/image.png"));
        controller
            .dispatch(AppAction::RecordAttachmentExport {
                attachment_ref: "attachment-1".to_owned(),
                outcome: AppExportOutcome::Exported,
            })
            .await
            .expect("export");
        assert_eq!(
            all(&controller)
                .attachments
                .transfers
                .first()
                .and_then(|transfer| transfer.export),
            Some(AppExportOutcome::Exported)
        );
        controller
            .dispatch(AppAction::CancelAttachment {
                attachment_ref: "attachment-1".to_owned(),
            })
            .await
            .expect("cancel");
    }

    #[tokio::test]
    async fn diagnostics_capture_and_export_are_projected() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::RefreshDiagnostics)
            .await
            .expect("capture");
        let snapshot = all(&controller).diagnostics;
        assert_eq!(snapshot.capture_id.as_deref(), Some("scenario-capture"));
        assert_eq!(snapshot.host_labels, vec!["host-1".to_owned()]);
        controller
            .dispatch(AppAction::ExportDiagnostics {
                path: "/tmp/report.json".to_owned(),
            })
            .await
            .expect("export");
        let snapshot = all(&controller).diagnostics;
        assert_eq!(snapshot.export_path.as_deref(), Some("/tmp/report.json"));
        assert_eq!(snapshot.exported_bytes, Some(15));
    }

    #[tokio::test]
    async fn closing_the_conversation_clears_the_scope() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        assert!(conversation(&controller).session.is_some());
        controller
            .dispatch(AppAction::CloseConversation)
            .await
            .expect("close");
        let snapshot = conversation(&controller);
        assert!(snapshot.session.is_none());
        assert_eq!(snapshot.status, LoadStatus::Idle);
        assert!(snapshot.timeline.is_empty());
    }

    #[tokio::test]
    async fn shell_hosts_sessions_and_search_are_dispatchable() {
        let (controller, _) = scenario_controller("sessions.multi-workspace");
        controller
            .dispatch(AppAction::RefreshShell)
            .await
            .expect("shell");
        assert_eq!(
            shell(&controller).auth,
            crate::app_state::snapshot::AuthState::Paired
        );
        controller
            .dispatch(AppAction::LoadSessions {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("sessions");
        assert_eq!(all(&controller).session_list.rows.len(), 3);
        controller
            .dispatch(AppAction::SearchSessions {
                query: "alpha".to_owned(),
            })
            .await
            .expect("search");
        assert_eq!(all(&controller).session_list.rows.len(), 2);
        controller
            .dispatch(AppAction::SearchSessions {
                query: String::new(),
            })
            .await
            .expect("clear search");
        controller
            .dispatch(AppAction::SetShowsArchived {
                shows_archived: true,
            })
            .await
            .expect("archived");
        let rows = all(&controller).session_list.rows;
        assert_eq!(rows.len(), 4);
        assert_eq!(rows.iter().filter(|row| row.archived).count(), 1);
        controller
            .dispatch(AppAction::SetActiveHost {
                host_id: Some("host-local".to_owned()),
            })
            .await
            .expect("active host");
        assert_eq!(
            shell(&controller).active_host.as_deref(),
            Some("host-local")
        );
        controller
            .dispatch(AppAction::DisconnectHost {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("disconnect");
        assert!(shell(&controller).active_host.is_none());
    }

    #[tokio::test]
    async fn drafts_round_trip_through_the_shared_controller() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        let session = SessionRef::new("host-local", "session-idle");
        controller
            .dispatch(AppAction::SaveDraft {
                session: session.clone(),
                text: "unsent text".to_owned(),
            })
            .await
            .expect("save draft");
        assert_eq!(
            conversation(&controller).draft.as_deref(),
            Some("unsent text")
        );
        assert_eq!(
            controller.read_draft(&session).await.expect("read draft"),
            Some("unsent text".to_owned())
        );

        controller
            .dispatch(AppAction::LoadDraft {
                session: session.clone(),
            })
            .await
            .expect("load draft");
        assert_eq!(
            conversation(&controller).draft.as_deref(),
            Some("unsent text")
        );

        controller
            .dispatch(AppAction::ClearDraft {
                session: session.clone(),
            })
            .await
            .expect("clear draft");
        assert!(conversation(&controller).draft.is_none());
        assert_eq!(controller.read_draft(&session).await.expect("read"), None);
    }

    #[tokio::test]
    async fn host_monitor_projects_connection_rows_and_stops() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        assert!(shell(&controller).hosts[0].connection_state.is_none());
        controller
            .dispatch(AppAction::StartHostMonitor {
                host_ids: vec!["host-local".to_owned()],
            })
            .await
            .expect("monitor");
        wait_until(&controller, |controller| {
            shell(controller).hosts[0].connection_state.as_deref() == Some("connected")
        })
        .await;
        controller
            .dispatch(AppAction::StopHostMonitor)
            .await
            .expect("stop monitor");
    }

    #[tokio::test]
    async fn device_lifecycle_and_default_host_are_applied() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::SelectDefaultHost {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("default host");
        let snapshot = shell(&controller);
        assert_eq!(snapshot.default_host.as_deref(), Some("host-local"));
        assert_eq!(snapshot.active_host.as_deref(), Some("host-local"));
        assert_eq!(snapshot.service, "whalerein_cloud");

        controller
            .dispatch(AppAction::ForgetDevice)
            .await
            .expect("forget");
        let snapshot = shell(&controller);
        assert_eq!(
            snapshot.auth,
            crate::app_state::snapshot::AuthState::SignedOut
        );
        assert!(snapshot.hosts.is_empty());
        assert!(snapshot.default_host.is_none());

        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::RevokeCloudHost {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("revoke host");
        let snapshot = shell(&controller);
        assert!(snapshot.hosts.is_empty());
        assert_eq!(snapshot.last_revocation_state.as_deref(), Some("revoked"));

        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::ForgetLocalDevice)
            .await
            .expect("forget local");
        assert!(shell(&controller).hosts.is_empty());
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::RevokeDevice)
            .await
            .expect("revoke device");
        assert!(shell(&controller).hosts.is_empty());
    }

    #[tokio::test]
    async fn diagnostics_clear_drops_the_capture() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::RefreshDiagnostics)
            .await
            .expect("diagnostics");
        assert!(all(&controller).diagnostics.capture_id.is_some());
        controller
            .dispatch(AppAction::ClearDiagnostics)
            .await
            .expect("clear diagnostics");
        let diagnostics = all(&controller).diagnostics;
        assert!(diagnostics.capture_id.is_none());
        assert!(diagnostics.summary.is_none());
        assert_eq!(diagnostics.document_bytes, 0);
    }

    #[test]
    fn scenario_summaries_cover_every_resolvable_id() {
        let summaries = crate::app_state::scenario::scenario_summaries();
        assert!(!summaries.is_empty());
        for summary in summaries {
            assert!(crate::app_state::scenario::scenario_by_id(summary.id).is_some());
        }
    }

    #[tokio::test]
    async fn cloud_actions_project_attempt_account_sessions_and_directory() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        let seeded = shell(&controller).cloud;
        assert!(seeded.account.is_some());
        assert!(!seeded.directory.is_empty());

        controller
            .dispatch(AppAction::CloudAuthStart {
                environment: "staging".to_owned(),
            })
            .await
            .expect("auth start");
        let cloud = shell(&controller).cloud;
        assert_eq!(cloud.platform, "ios");
        assert_eq!(cloud.environment, "staging");
        assert!(cloud.auth_attempt.is_some());

        controller
            .dispatch(AppAction::CloudAuthRecover)
            .await
            .expect("recover");
        let cloud = shell(&controller).cloud;
        assert!(cloud.auth_attempt.is_none());
        assert!(cloud.account.is_some());

        controller
            .dispatch(AppAction::RefreshCloudAccount)
            .await
            .expect("refresh account");
        assert!(shell(&controller).cloud.account.is_some());
        assert!(!shell(&controller).cloud.logout_pending);

        controller
            .dispatch(AppAction::CloudAuthStartAndroid {
                environment: "production".to_owned(),
            })
            .await
            .expect("android auth start");
        let cloud = shell(&controller).cloud;
        assert_eq!(cloud.platform, "android");
        assert!(cloud.auth_attempt.is_some());

        controller
            .dispatch(AppAction::CloudAuthCancel)
            .await
            .expect("cancel");
        assert!(shell(&controller).cloud.auth_attempt.is_none());

        controller
            .dispatch(AppAction::CloudAuthComplete {
                callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
            })
            .await
            .expect("complete");
        let cloud = shell(&controller).cloud;
        assert!(cloud.auth_attempt.is_none());
        assert!(cloud.account.is_some());

        controller
            .dispatch(AppAction::CloudDirectory)
            .await
            .expect("directory");
        let hosts = shell(&controller).cloud.directory;
        assert_eq!(hosts[0].host_id, "host-local");
        assert_eq!(hosts[0].device_access, "granted");

        controller
            .dispatch(AppAction::ConnectCloud {
                host_id: "host-local".to_owned(),
            })
            .await
            .expect("connect");
        let cloud = shell(&controller).cloud;
        assert!(cloud.connecting_host_id.is_none());
        assert_eq!(cloud.last_connect.expect("connect").host_id, "host-local");

        controller
            .dispatch(AppAction::CloudAccountSessions)
            .await
            .expect("sessions");
        let cloud = shell(&controller).cloud;
        assert_eq!(cloud.sessions.len(), 2);
        assert_eq!(
            cloud.current_session_id.as_deref(),
            Some("session-scenario")
        );

        controller
            .dispatch(AppAction::CloudRevokeSession {
                session_id: "session-scenario".to_owned(),
            })
            .await
            .expect("revoke current");
        let cloud = shell(&controller).cloud;
        assert!(cloud.account.is_none());
        assert!(cloud.sessions.iter().any(|row| row.state == "revoked"));

        controller
            .dispatch(AppAction::CloudRevokeAllSessions)
            .await
            .expect("revoke all");
        assert!(shell(&controller).cloud.logout_pending);

        controller
            .dispatch(AppAction::CloudSignOut)
            .await
            .expect("sign out");
        // The deterministic backend reports a pending remote sign-out.
        assert!(shell(&controller).cloud.logout_pending);
        assert!(shell(&controller).cloud.account.is_none());
    }

    #[tokio::test]
    async fn cloud_failures_are_scoped_to_the_operation_that_failed() {
        let controller = scenario_controller_with_behavior(
            "conversation.idle-ready",
            crate::app_state::scenario::ScenarioBehavior {
                cloud_failure: true,
                ..Default::default()
            },
        );
        let actions = [
            AppAction::CloudAuthStart {
                environment: "production".to_owned(),
            },
            AppAction::CloudAuthStartAndroid {
                environment: "production".to_owned(),
            },
            AppAction::CloudAuthRecover,
            AppAction::CloudAuthComplete {
                callback_url: "whalerein://auth/callback?code=x&state=y".to_owned(),
            },
            AppAction::CloudAuthCancel,
            AppAction::CloudSignOut,
            AppAction::CloudAccountSessions,
            AppAction::CloudRevokeSession {
                session_id: "session-scenario".to_owned(),
            },
            AppAction::CloudRevokeAllSessions,
            AppAction::CloudDirectory,
            AppAction::ConnectCloud {
                host_id: "host-local".to_owned(),
            },
            AppAction::RevokeCloudHost {
                host_id: "host-local".to_owned(),
            },
        ];
        for action in actions {
            let error = controller
                .dispatch(action.clone())
                .await
                .expect_err("cloud failure");
            assert_eq!(error.code, ErrorCode::HostOffline, "{action:?}");
        }
        let cloud = shell(&controller).cloud;
        assert!(cloud.error.is_some());
        assert_eq!(
            cloud.error_scope,
            crate::app_state::stores::cloud::SCOPE_REVOKE
        );
    }

    #[tokio::test]
    async fn a_revoked_cloud_refresh_clears_the_local_account() {
        let controller = scenario_controller_with_behavior(
            "conversation.idle-ready",
            crate::app_state::scenario::ScenarioBehavior {
                cloud_unauthorized: true,
                ..Default::default()
            },
        );
        let error = controller
            .dispatch(AppAction::RefreshCloudAccount)
            .await
            .expect_err("revoked");
        assert_eq!(error.code, ErrorCode::Unauthorized);
        let cloud = shell(&controller).cloud;
        assert!(cloud.account.is_none());
        assert!(cloud.logout_pending);
        assert_eq!(
            cloud.error_scope,
            crate::app_state::stores::cloud::SCOPE_ACCOUNT
        );
    }

    #[tokio::test]
    async fn cloud_actions_reject_invalid_input_before_io() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        for action in [
            AppAction::CloudAuthStart {
                environment: "bad\u{0}".to_owned(),
            },
            AppAction::CloudAuthComplete {
                callback_url: String::new(),
            },
            AppAction::CloudRevokeSession {
                session_id: String::new(),
            },
            AppAction::ConnectCloud {
                host_id: "bad\u{0}".to_owned(),
            },
        ] {
            let error = controller.dispatch(action).await.expect_err("invalid");
            assert_eq!(error.code, ErrorCode::InvalidInput);
        }
    }

    #[tokio::test]
    async fn pairing_prompt_approve_projects_the_host_and_outcome() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        let prompt = wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        let prompt = prompt.prompt.expect("prompt");
        let scenario = crate::app_state::scenario::scenario_by_id("conversation.idle-ready")
            .expect("scenario");
        assert_eq!(prompt.host_id, scenario.host_id);
        assert_eq!(prompt.fingerprint, "ab".repeat(32));
        assert_eq!(
            prompt.expires_at_unix_ms,
            scenario.now_unix_ms + crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS as i64
        );
        assert!(!prompt.fingerprint_display.is_empty());
        assert_eq!(prompt.display_name, "Studio Mac");

        controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: Some(prompt.fingerprint.clone()),
            })
            .await
            .expect("approve");
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        assert!(!pairing.loading);
        assert!(pairing.prompt.is_none());
        let outcome = pairing.outcome.expect("outcome");
        assert_eq!(outcome.host_id.as_deref(), Some(scenario.host_id.as_str()));
        assert!(outcome.code.is_none());
    }

    #[tokio::test]
    async fn pairing_reject_reports_cancelled_without_a_host() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        controller
            .dispatch(AppAction::PairingDecide {
                approved: false,
                expected_fingerprint: None,
            })
            .await
            .expect("reject");
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        let outcome = pairing.outcome.expect("outcome");
        assert!(outcome.host_id.is_none());
        assert_eq!(outcome.code.as_deref(), Some("cancelled"));
    }

    #[tokio::test]
    async fn pairing_cancel_clears_the_prompt_and_allows_a_new_attempt() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        controller
            .dispatch(AppAction::PairingCancel)
            .await
            .expect("cancel");
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        assert!(pairing.prompt.is_none());
        assert_eq!(
            pairing.outcome.and_then(|outcome| outcome.code).as_deref(),
            Some("cancelled")
        );

        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("retry after cancel");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        controller
            .dispatch(AppAction::PairingCancel)
            .await
            .expect("cancel retry");
    }

    #[tokio::test(start_paused = true)]
    async fn pairing_decision_timeout_rejects_the_prompt() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        tokio::time::advance(Duration::from_millis(
            crate::app_state::policy::PAIRING_DECISION_TIMEOUT_MS + 1,
        ))
        .await;
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        assert!(pairing.prompt.is_none());
        let outcome = pairing.outcome.expect("outcome");
        assert!(outcome.host_id.is_none());
        assert_eq!(outcome.code.as_deref(), Some("timeout"));
    }

    #[tokio::test(start_paused = true)]
    async fn pairing_start_timeout_fences_the_attempt_for_a_retry() {
        let controller = scenario_controller_with_behavior(
            "conversation.idle-ready",
            crate::app_state::scenario::ScenarioBehavior {
                pairing_silent: true,
                ..Default::default()
            },
        );
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        // Let the supervisor register its prompt window before advancing.
        tokio::time::sleep(Duration::from_millis(1)).await;
        tokio::time::advance(Duration::from_millis(
            crate::app_state::policy::PAIRING_PROMPT_TIMEOUT_MS + 1,
        ))
        .await;
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        let outcome = pairing.outcome.expect("outcome");
        assert_eq!(outcome.code.as_deref(), Some("timeout"));

        // A timed-out attempt never delivered a prompt, so a retry must not be
        // refused as a conflict.
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("retry");
        controller
            .dispatch(AppAction::PairingCancel)
            .await
            .expect("cancel");
    }

    #[tokio::test]
    async fn pairing_inputs_and_conflicts_are_typed() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        for invitation in [
            String::new(),
            "x".repeat(crate::app_state::policy::MAX_INVITATION_BYTES + 1),
        ] {
            let error = controller
                .dispatch(AppAction::PairingStart { invitation })
                .await
                .expect_err("invalid invitation");
            assert_eq!(error.code, ErrorCode::InvalidInput);
        }
        let error = controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: None,
            })
            .await
            .expect_err("no attempt");
        assert_eq!(error.code, ErrorCode::Conflict);

        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        let error = controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect_err("already running");
        assert_eq!(error.code, ErrorCode::Conflict);

        let error = controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: Some("zz".to_owned()),
            })
            .await
            .expect_err("malformed fingerprint");
        assert_eq!(error.code, ErrorCode::InvalidInput);
        assert!(pairing(&controller).prompt.is_some());

        // The pending prompt still answers normally after the malformed call.
        controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: None,
            })
            .await
            .expect("approve");
        wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        let error = controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: None,
            })
            .await
            .expect_err("already answered");
        assert_eq!(error.code, ErrorCode::Conflict);
    }

    #[tokio::test]
    async fn forgetting_the_device_aborts_a_pending_pairing() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        controller
            .dispatch(AppAction::ForgetLocalDevice)
            .await
            .expect("forget");
        let pairing = pairing(&controller);
        assert!(pairing.prompt.is_none());
        assert!(pairing.outcome.is_none());
        assert!(!pairing.loading);
    }

    #[tokio::test]
    async fn pairing_failure_before_the_prompt_is_terminal() {
        let controller = scenario_controller_with_behavior(
            "conversation.idle-ready",
            crate::app_state::scenario::ScenarioBehavior {
                pairing_fails: true,
                ..Default::default()
            },
        );
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        assert!(pairing.prompt.is_none());
        assert_eq!(
            pairing.outcome.and_then(|outcome| outcome.code).as_deref(),
            Some("unavailable")
        );
    }

    #[tokio::test]
    async fn pairing_expected_fingerprint_mismatch_is_reported() {
        let (controller, _) = scenario_controller("conversation.idle-ready");
        controller
            .dispatch(AppAction::PairingStart {
                invitation: "whalerein://pair?v=1&host=host-local&token=t".to_owned(),
            })
            .await
            .expect("start");
        wait_pairing(&controller, |pairing| pairing.prompt.is_some()).await;
        controller
            .dispatch(AppAction::PairingDecide {
                approved: true,
                expected_fingerprint: Some("cd".repeat(32)),
            })
            .await
            .expect("decide");
        let pairing = wait_pairing(&controller, |pairing| pairing.outcome.is_some()).await;
        assert_eq!(
            pairing.outcome.and_then(|outcome| outcome.code).as_deref(),
            Some("host_fingerprint_mismatch")
        );
    }

    #[tokio::test]
    async fn fixed_clock_and_scenario_backend_are_exposed() {
        let controller =
            AppController::for_scenario("conversation.idle-ready").expect("controller");
        controller
            .dispatch(AppAction::SendMessage {
                text: "hello".to_owned(),
                delivery: AppDeliveryChoice::Queue,
            })
            .await
            .expect("send");
        assert_eq!(controller.now_unix_ms(), 1_700_000_500_000);
        let _: Arc<dyn CoreBackend> = Arc::new(
            crate::app_state::scenario::scenario_by_id("conversation.idle-ready")
                .map(ScenarioBackend::new)
                .expect("scenario"),
        );
    }
}
