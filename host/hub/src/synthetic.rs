//! Synthetic third-product adapter for tests.
//!
//! **Test-only fixture, always compiled.** It exists so the shared Host
//! authorization, routing, journal, inventory, approval and isolation code can
//! be exercised against a product that is not Codex and not DSH. It is never
//! registered by the shipped application and it carries no native behavior
//! claims.
//!
//! It provides two concurrently attachable instances with colliding native
//! session ids, asymmetric capabilities, configurable isolated/shared stores,
//! delayed or stalled reads, disconnect-after-admission and approval/question
//! fixtures that reuse identical native ids across instances.

use std::collections::{HashMap, HashSet};
use std::sync::atomic::{AtomicUsize, Ordering};
use std::sync::{Arc, Mutex, MutexGuard, RwLock};
use std::time::Duration;

use async_trait::async_trait;
use tokio::sync::{mpsc, Semaphore};

use crate::adapter::{
    complete_page, observation_only, AdapterError, AgentAdapter, AgentCandidate, AgentConnection,
    AttachedInstance, EndpointRef, InstallState, ModelCatalog, ModelOption, WatchStream,
};
use crate::types::{
    ApprovalRequest, CapabilitySet, Completeness, Decision, ExecutionOutcome, HistoryBlock,
    HistoryCursor, HistoryMessage, HistoryPage, InstanceIdentity, Interests, MessageReplyEvidence,
    NativeCommand, NativeSessionId, OperationKind, QuestionAnswer, QuestionRequest, QueueEntry,
    Receipt, RuntimeState, ScopeProof, SessionPage, SessionSummary, SourceEvent, StoreKind,
    TurnInput,
};

/// One-shot barrier used to make delayed or stalled adapter behavior
/// deterministic in tests.
#[derive(Clone)]
pub struct Gate {
    entered: Arc<Semaphore>,
    release: Arc<Semaphore>,
}

impl Default for Gate {
    fn default() -> Self {
        Self {
            entered: Arc::new(Semaphore::new(0)),
            release: Arc::new(Semaphore::new(0)),
        }
    }
}

impl Gate {
    pub fn new() -> Self {
        Self::default()
    }

    pub fn signal_entered(&self) {
        self.entered.add_permits(1);
    }

    pub async fn wait_entered(&self) {
        let permit = self.entered.acquire().await;
        if let Ok(permit) = permit {
            permit.forget();
        }
    }

    pub fn release(&self) {
        self.release.add_permits(1);
    }

    pub async fn wait_release(&self) {
        let permit = self.release.acquire().await;
        if let Ok(permit) = permit {
            permit.forget();
        }
    }
}

/// Inventory behavior for the synthetic connection.
#[derive(Clone, Copy, Debug, PartialEq, Eq)]
pub enum InventoryMode {
    /// One complete page.
    Complete,
    /// One partial page with no next cursor.
    Partial,
    /// A partial first page followed by a stalled second page.
    StallAfterFirst,
    /// One explicitly complete empty page.
    Empty,
    /// Fixed-size pages, each returning the next slice and a cursor until the
    /// final slice. Models sources whose inventory spans multiple pages.
    Paged(usize),
}

#[derive(Clone, Debug)]
pub struct SyntheticAttachment {
    pub reference: String,
    pub media_type: String,
    pub name: String,
    pub data: Vec<u8>,
    /// Declared byte length. `None` reports the actual data length.
    pub declared_size: Option<u64>,
    /// Fail the first pull like a native reader that disappeared.
    pub pull_error: bool,
}

/// One synthetic instance description.
#[derive(Clone)]
pub struct SyntheticInstanceSpec {
    pub registration: String,
    pub label: String,
    pub fingerprint: String,
    pub store: StoreKind,
    pub capabilities: CapabilitySet,
    /// Composer `/` catalog served when the instance advertises
    /// `OperationKind::ListComposerCommands`.
    pub composer_commands: Vec<crate::ComposerCommand>,
    pub sessions: Vec<SessionSummary>,
    pub approvals: Vec<ApprovalRequest>,
    pub questions: Vec<QuestionRequest>,
    #[cfg(test)]
    pub question_inventory: Option<crate::question::NativeQuestionInventory>,
    #[cfg(test)]
    pub question_read_error: Option<fn() -> AdapterError>,
    #[cfg(test)]
    pub question_read_unsupported: bool,
    pub model_read: Option<crate::SessionModel>,
    pub wait_state: Option<crate::WaitState>,
    #[cfg(test)]
    pub wait_error: Option<fn() -> AdapterError>,
    #[cfg(test)]
    pub attach_error: Option<fn() -> AdapterError>,
    #[cfg(any(test, feature = "test-support"))]
    pub approval_list_error: Option<fn() -> AdapterError>,
    /// One-shot barrier that stalls an approval inventory read while the test
    /// changes Host state (uncheck/re-attach the Agent).
    pub approval_list_gate: Option<Gate>,
    #[cfg(test)]
    pub attachment_open_error: Option<fn() -> AdapterError>,
    #[cfg(test)]
    pub attachment_pull_error_fn: Option<fn() -> AdapterError>,
    #[cfg(test)]
    pub read_history_error: Option<fn() -> AdapterError>,
    pub history: Vec<HistoryMessage>,
    pub inventory_mode: InventoryMode,
    pub list_gate: Option<Gate>,
    /// One-shot barrier that blocks a native create inside the adapter.
    pub create_gate: Option<Gate>,
    pub execute_gate: Option<Gate>,
    pub read_gate: Option<Gate>,
    /// Phase reported by `read_state`; Codex reports `"active"` while running.
    pub runtime_phase: String,
    /// One-shot barrier that makes a stale `read_state` sample deterministic.
    pub state_gate: Option<Gate>,
    pub disconnect_after_admit: bool,
    pub read_delay: Option<Duration>,
    pub attachments: Vec<SyntheticAttachment>,
    pub queue: Vec<QueueEntry>,
}

impl SyntheticInstanceSpec {
    pub fn new(registration: &str, label: &str, fingerprint: &str, store: StoreKind) -> Self {
        Self {
            registration: registration.to_string(),
            label: label.to_string(),
            fingerprint: fingerprint.to_string(),
            store,
            capabilities: observation_only(),
            composer_commands: Vec::new(),
            sessions: Vec::new(),
            approvals: Vec::new(),
            questions: Vec::new(),
            #[cfg(test)]
            question_inventory: None,
            #[cfg(test)]
            question_read_error: None,
            #[cfg(test)]
            question_read_unsupported: false,
            model_read: None,
            wait_state: None,
            #[cfg(test)]
            wait_error: None,
            #[cfg(test)]
            attach_error: None,
            #[cfg(any(test, feature = "test-support"))]
            approval_list_error: None,
            approval_list_gate: None,
            #[cfg(test)]
            attachment_open_error: None,
            #[cfg(test)]
            attachment_pull_error_fn: None,
            #[cfg(test)]
            read_history_error: None,
            history: Vec::new(),
            inventory_mode: InventoryMode::Complete,
            list_gate: None,
            create_gate: None,
            execute_gate: None,
            read_gate: None,
            runtime_phase: "idle".into(),
            state_gate: None,
            disconnect_after_admit: false,
            read_delay: None,
            attachments: Vec::new(),
            queue: Vec::new(),
        }
    }

    /// Observation only (list, history, state, watch).
    pub fn observation_only(mut self) -> Self {
        self.capabilities = observation_only();
        self
    }

    /// Add every mutation capability.
    /// Advertise and serve session creation.
    pub fn with_create(mut self) -> Self {
        self.capabilities.insert(OperationKind::CreateSession);
        self
    }

    pub fn with_wait_state(mut self, state: crate::WaitState) -> Self {
        self.capabilities.insert(OperationKind::Wait);
        self.wait_state = Some(state);
        self
    }

    pub fn with_send(mut self) -> Self {
        for kind in [
            OperationKind::Send,
            OperationKind::Interrupt,
            OperationKind::Fork,
            OperationKind::SetModel,
            OperationKind::QueueList,
            OperationKind::QueueEdit,
            OperationKind::QueueRemove,
            OperationKind::QueuePromote,
            OperationKind::Approve,
            OperationKind::AnswerQuestion,
            OperationKind::AttachmentOpen,
            OperationKind::AttachmentPull,
            OperationKind::AttachmentClose,
            OperationKind::ReadMessageReply,
        ] {
            self.capabilities.insert(kind);
        }
        self
    }

    pub fn with_models(mut self) -> Self {
        self.capabilities.insert(OperationKind::ListModels);
        self
    }

    /// Advertise and serve one composer `/` command and skill catalog.
    pub fn with_composer_commands(mut self, commands: Vec<crate::ComposerCommand>) -> Self {
        self.capabilities
            .insert(OperationKind::ListComposerCommands);
        self.composer_commands = commands;
        self
    }

    pub fn with_attachment(
        mut self,
        reference: &str,
        media_type: &str,
        name: &str,
        data: Vec<u8>,
    ) -> Self {
        self.attachments.push(SyntheticAttachment {
            reference: reference.to_string(),
            media_type: media_type.to_string(),
            name: name.to_string(),
            data,
            declared_size: None,
            pull_error: false,
        });
        self
    }

    /// Add one attachment whose pull fails after the handle is opened.
    pub fn with_attachment_pull_error(
        mut self,
        reference: &str,
        media_type: &str,
        name: &str,
        data: Vec<u8>,
    ) -> Self {
        self.attachments.push(SyntheticAttachment {
            reference: reference.to_string(),
            media_type: media_type.to_string(),
            name: name.to_string(),
            data,
            declared_size: None,
            pull_error: true,
        });
        self
    }

    /// Add one attachment whose open reports a size that may differ from the
    /// bytes it later pulls. Used to prove the Host never caches a mismatch.
    pub fn with_attachment_declared_size(
        mut self,
        reference: &str,
        media_type: &str,
        name: &str,
        data: Vec<u8>,
        declared_size: u64,
    ) -> Self {
        self.attachments.push(SyntheticAttachment {
            reference: reference.to_string(),
            media_type: media_type.to_string(),
            name: name.to_string(),
            data,
            declared_size: Some(declared_size),
            pull_error: false,
        });
        self
    }

    pub fn with_session(mut self, session: SessionSummary) -> Self {
        self.sessions.push(session);
        self
    }

    pub fn with_history(mut self, messages: Vec<HistoryMessage>) -> Self {
        self.history = messages;
        self
    }

    pub fn with_queue(mut self, entries: Vec<QueueEntry>) -> Self {
        self.capabilities.insert(OperationKind::QueueList);
        self.queue = entries;
        self
    }

    pub fn with_approval(mut self, request: ApprovalRequest) -> Self {
        self.approvals.push(request);
        self
    }

    #[cfg(test)]
    pub fn with_attach_error(mut self, error: fn() -> AdapterError) -> Self {
        self.attach_error = Some(error);
        self
    }

    #[cfg(any(test, feature = "test-support"))]
    pub fn with_approval_list_error(mut self, error: fn() -> AdapterError) -> Self {
        self.approval_list_error = Some(error);
        self
    }

    /// Stall one `approvals` inventory read while the test changes Host state.
    pub fn with_approval_list_gate(mut self, gate: Gate) -> Self {
        self.approval_list_gate = Some(gate);
        self
    }

    #[cfg(test)]
    pub fn with_attachment_open_error(mut self, error: fn() -> AdapterError) -> Self {
        self.attachment_open_error = Some(error);
        self
    }

    #[cfg(test)]
    pub fn with_attachment_pull_error_fn(mut self, error: fn() -> AdapterError) -> Self {
        self.attachment_pull_error_fn = Some(error);
        self
    }

    #[cfg(test)]
    pub fn with_read_history_error(mut self, error: fn() -> AdapterError) -> Self {
        self.read_history_error = Some(error);
        self
    }

    pub fn with_question(mut self, request: QuestionRequest) -> Self {
        self.questions.push(request);
        self
    }

    pub fn with_execute_gate(mut self, gate: Gate) -> Self {
        self.execute_gate = Some(gate);
        self
    }

    /// Stall one `create_session` call while the test changes Host state.
    pub fn with_create_gate(mut self, gate: Gate) -> Self {
        self.create_gate = Some(gate);
        self
    }

    pub fn with_read_gate(mut self, gate: Gate) -> Self {
        self.read_gate = Some(gate);
        self
    }

    /// Report a specific runtime phase from `read_state`.
    pub fn with_runtime_phase(mut self, phase: &str) -> Self {
        self.runtime_phase = phase.to_string();
        self
    }

    /// Stall the first `read_state` after it captures the current phase. The
    /// captured phase is returned once released, so a concurrent state change
    /// can make the phase older than the watch revision.
    pub fn with_state_gate(mut self, gate: Gate) -> Self {
        self.state_gate = Some(gate);
        self
    }

    pub fn disconnect_after_admit(mut self) -> Self {
        self.disconnect_after_admit = true;
        self
    }

    pub fn candidate(&self) -> AgentCandidate {
        AgentCandidate {
            product: "synthetic".into(),
            agent_key: self.registration.clone(),
            profile: self.label.clone(),
            locator: None,
            display_hint: self.label.clone(),
            instance_id: None,
            registration_key: self.registration.clone(),
            label: self.label.clone(),
            endpoint: EndpointRef {
                fingerprint: self.fingerprint.clone(),
                descriptor: format!("synthetic:{}", self.fingerprint),
            },
            store: self.store.clone(),
            install: InstallState::Installed,
            live: true,
        }
    }
}

struct Runtime {
    spec: SyntheticInstanceSpec,
    incarnation: RwLock<String>,
    execute_count: AtomicUsize,
    create_count: AtomicUsize,
    resolve_count: AtomicUsize,
    answer_count: AtomicUsize,
    list_calls: AtomicUsize,
    approval_list_reads: AtomicUsize,
    state_reads: AtomicUsize,
    max_pull_bytes: AtomicUsize,
    attachment_open_count: AtomicUsize,
    attachment_close_count: AtomicUsize,
    watchers: Mutex<Vec<mpsc::Sender<SourceEvent>>>,
    /// Pending approvals/questions currently reported by inventory reads. The
    /// fixture can replace them to model a desktop user resolving one.
    approvals: Mutex<Vec<ApprovalRequest>>,
    questions: Mutex<Vec<QuestionRequest>>,
    /// Pending native question batches; tests can install or clear them to
    /// model a question arriving or being answered after the alert baseline.
    #[cfg(test)]
    question_inventory: Mutex<Option<crate::question::NativeQuestionInventory>>,
    /// One-shot replacement for the fixed `approval_list_error` /
    /// `question_read_error` fixture, so a test can fail an inventory read
    /// after a baseline was already established and recover later.
    #[cfg(any(test, feature = "test-support"))]
    approval_list_failure: Mutex<Option<fn() -> AdapterError>>,
    #[cfg(test)]
    question_list_failure: Mutex<Option<fn() -> AdapterError>>,
    sessions: Mutex<Vec<SessionSummary>>,
    inventory_mode: Mutex<InventoryMode>,
    list_gate: Mutex<Option<Gate>>,
    runtime_phase: Mutex<String>,
    state_gate: Mutex<Option<Gate>>,
    create_failure: Mutex<Option<AdapterError>>,
    guards: Mutex<HashMap<String, String>>,
    resolved: Mutex<HashSet<String>>,
    answered: Mutex<HashSet<String>>,
    /// Every `NativeCommand::Send` input observed, including the richer
    /// `TurnInput::Content` shape produced for attachment prompts.
    #[cfg(test)]
    sent_inputs: Mutex<Vec<TurnInput>>,
}

impl Runtime {
    fn new(spec: SyntheticInstanceSpec, incarnation: &str) -> Self {
        // Clone before `spec` moves into the runtime.
        let pending_approvals = spec.approvals.clone();
        let pending_questions = spec.questions.clone();
        #[cfg(test)]
        let pending_question_inventory = spec.question_inventory.clone();
        #[cfg(any(test, feature = "test-support"))]
        let approval_list_failure = spec.approval_list_error;
        let guards = spec
            .approvals
            .iter()
            .map(|request| (request.native_id.clone(), request.native_guard.clone()))
            .chain(
                spec.questions
                    .iter()
                    .map(|request| (request.native_id.clone(), request.native_guard.clone())),
            )
            .collect();
        Self {
            sessions: Mutex::new(spec.sessions.clone()),
            inventory_mode: Mutex::new(spec.inventory_mode),
            list_gate: Mutex::new(spec.list_gate.clone()),
            runtime_phase: Mutex::new(spec.runtime_phase.clone()),
            state_gate: Mutex::new(spec.state_gate.clone()),
            create_failure: Mutex::new(None),
            guards: Mutex::new(guards),
            spec,
            incarnation: RwLock::new(incarnation.to_string()),
            execute_count: AtomicUsize::new(0),
            create_count: AtomicUsize::new(0),
            resolve_count: AtomicUsize::new(0),
            answer_count: AtomicUsize::new(0),
            list_calls: AtomicUsize::new(0),
            approval_list_reads: AtomicUsize::new(0),
            state_reads: AtomicUsize::new(0),
            max_pull_bytes: AtomicUsize::new(0),
            attachment_open_count: AtomicUsize::new(0),
            attachment_close_count: AtomicUsize::new(0),
            watchers: Mutex::new(Vec::new()),
            approvals: Mutex::new(pending_approvals),
            questions: Mutex::new(pending_questions),
            #[cfg(test)]
            question_inventory: Mutex::new(pending_question_inventory),
            #[cfg(any(test, feature = "test-support"))]
            approval_list_failure: Mutex::new(approval_list_failure),
            #[cfg(test)]
            question_list_failure: Mutex::new(None),
            resolved: Mutex::new(HashSet::new()),
            answered: Mutex::new(HashSet::new()),
            #[cfg(test)]
            sent_inputs: Mutex::new(Vec::new()),
        }
    }

    fn lock(&self) -> MutexGuard<'_, Vec<mpsc::Sender<SourceEvent>>> {
        self.watchers
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
    }
}

/// Test-only synthetic product adapter.
pub struct SyntheticAdapter {
    runtimes: Vec<Arc<Runtime>>,
}

impl SyntheticAdapter {
    /// Build an adapter with instance incarnation `inc-1`.
    pub fn new(specs: Vec<SyntheticInstanceSpec>) -> Self {
        let runtimes = specs
            .into_iter()
            .map(|spec| Arc::new(Runtime::new(spec, "inc-1")))
            .collect();
        Self { runtimes }
    }

    fn runtime(&self, registration: &str) -> Option<Arc<Runtime>> {
        self.runtimes
            .iter()
            .find(|runtime| runtime.spec.registration == registration)
            .cloned()
    }

    fn runtime_for_fingerprint(&self, fingerprint: &str) -> Option<Arc<Runtime>> {
        self.runtimes
            .iter()
            .find(|runtime| runtime.spec.fingerprint == fingerprint)
            .cloned()
    }

    /// Discovery candidate without going through `discover`.
    pub fn candidate(&self, registration: &str) -> Option<AgentCandidate> {
        self.runtime(registration)
            .map(|runtime| runtime.spec.candidate())
    }

    /// Inject one source event into every live watch for an instance.
    pub fn emit(&self, registration: &str, event: SourceEvent) -> usize {
        let Some(runtime) = self.runtime(registration) else {
            return 0;
        };
        let mut guard = runtime.lock();
        guard.retain_mut(|sender| match sender.try_send(event.clone()) {
            Ok(()) => true,
            Err(mpsc::error::TrySendError::Full(_)) => true,
            Err(mpsc::error::TrySendError::Closed(_)) => false,
        });
        guard.len()
    }

    /// Number of live watch streams for one instance. Tests use it to wait
    /// until a background detector has attached its own watch.
    pub fn watcher_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.lock().len())
            .unwrap_or(0)
    }

    /// Replace the pending approval inventory reported for one instance.
    pub fn set_approvals(&self, registration: &str, approvals: Vec<ApprovalRequest>) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = approvals;
        true
    }

    /// Replace the pending question inventory reported for one instance.
    pub fn set_questions(&self, registration: &str, questions: Vec<QuestionRequest>) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .questions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = questions;
        true
    }

    /// Replace the pending native question batches reported for one instance.
    /// `None` clears batch support so the legacy flattened inventory is used.
    #[cfg(test)]
    pub fn set_question_inventory(
        &self,
        registration: &str,
        inventory: Option<crate::question::NativeQuestionInventory>,
    ) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .question_inventory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = inventory;
        true
    }

    /// Replace the failure returned by subsequent approval inventory reads.
    /// `None` restores a healthy read. Available to unit and integration tests.
    #[cfg(any(test, feature = "test-support"))]
    pub fn set_approval_list_error(
        &self,
        registration: &str,
        error: Option<fn() -> AdapterError>,
    ) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .approval_list_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = error;
        true
    }

    /// Replace the failure returned by subsequent question inventory reads.
    /// `None` restores a healthy read. Only available to unit tests.
    #[cfg(test)]
    pub fn set_question_list_error(
        &self,
        registration: &str,
        error: Option<fn() -> AdapterError>,
    ) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .question_list_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = error;
        true
    }

    /// Change the phase subsequent `read_state` calls report for one instance.
    pub fn set_runtime_phase(&self, registration: &str, phase: &str) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .runtime_phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = phase.to_string();
        true
    }

    /// Arm the one-shot `read_state` barrier after a watch baseline exists.
    pub fn arm_state_gate(&self, registration: &str, gate: Gate) -> bool {
        let Some(runtime) = self.runtime(registration) else {
            return false;
        };
        *runtime
            .state_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner()) = Some(gate);
        true
    }

    pub fn fail_next_create(&self, registration: &str, error: AdapterError) {
        let runtime = self
            .runtime(registration)
            .expect("synthetic create instance");
        *runtime.create_failure.lock().unwrap() = Some(error);
    }

    /// Every `Send` prompt this instance received, in order.
    #[cfg(test)]
    pub fn sent_inputs(&self, registration: &str) -> Vec<TurnInput> {
        self.runtime(registration)
            .map(|runtime| {
                runtime
                    .sent_inputs
                    .lock()
                    .unwrap_or_else(|poisoned| poisoned.into_inner())
                    .clone()
            })
            .unwrap_or_default()
    }

    pub fn execute_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.execute_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    pub fn create_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.create_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Native attachment handles opened so far.
    pub fn attachment_open_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.attachment_open_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Native attachment handles closed so far.
    pub fn attachment_close_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.attachment_close_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Largest single chunk size the Host has requested so far.
    pub fn max_pull_bytes(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.max_pull_bytes.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    pub fn resolve_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.resolve_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    pub fn answer_count(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.answer_count.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Change the runtime incarnation without changing the registration.
    pub fn set_incarnation(&self, registration: &str, incarnation: &str) {
        if let Some(runtime) = self.runtime(registration) {
            *runtime
                .incarnation
                .write()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = incarnation.to_string();
        }
    }

    /// Replace the inventory reported by the next list call.
    pub fn set_inventory(&self, registration: &str, sessions: Vec<SessionSummary>) {
        if let Some(runtime) = self.runtime(registration) {
            *runtime
                .sessions
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = sessions;
        }
    }

    /// Install or remove the list-page gate after construction.
    pub fn set_list_gate(&self, registration: &str, gate: Option<Gate>) {
        if let Some(runtime) = self.runtime(registration) {
            *runtime
                .list_gate
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = gate;
        }
    }

    pub fn set_inventory_mode(&self, registration: &str, mode: InventoryMode) {
        if let Some(runtime) = self.runtime(registration) {
            *runtime
                .inventory_mode
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner()) = mode;
        }
    }

    /// Number of `list_sessions` calls made by one synthetic instance.
    pub fn list_calls(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.list_calls.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Number of `approvals` inventory reads made by one synthetic instance.
    pub fn approval_list_reads(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.approval_list_reads.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Number of `read_state` calls made by one synthetic instance.
    pub fn state_reads(&self, registration: &str) -> usize {
        self.runtime(registration)
            .map(|runtime| runtime.state_reads.load(Ordering::SeqCst))
            .unwrap_or(0)
    }

    /// Rotate the adapter-owned native guard for one native request.
    pub fn rotate_native_guard(&self, registration: &str, native_id: &str, guard: &str) {
        if let Some(runtime) = self.runtime(registration) {
            runtime
                .guards
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .insert(native_id.to_string(), guard.to_string());
        }
    }
}

#[async_trait]
impl AgentAdapter for SyntheticAdapter {
    fn product_key(&self) -> &'static str {
        "synthetic"
    }

    async fn discover(&self) -> Result<Vec<AgentCandidate>, AdapterError> {
        Ok(self
            .runtimes
            .iter()
            .map(|runtime| runtime.spec.candidate())
            .collect())
    }

    async fn attach(&self, candidate: &AgentCandidate) -> Result<AttachedInstance, AdapterError> {
        #[cfg(test)]
        if let Some(error) = self
            .runtime_for_fingerprint(&candidate.endpoint.fingerprint)
            .and_then(|runtime| runtime.spec.attach_error)
        {
            return Err(error());
        }
        let runtime = self
            .runtime_for_fingerprint(&candidate.endpoint.fingerprint)
            .ok_or_else(|| AdapterError::AttachmentRejected("unknown synthetic endpoint".into()))?;
        let incarnation = runtime
            .incarnation
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let identity = InstanceIdentity {
            product_key: "synthetic".to_string(),
            registration: runtime.spec.registration.clone(),
            incarnation,
            label: runtime.spec.label.clone(),
            store: runtime.spec.store.clone(),
        };
        let history = runtime.spec.history.clone();
        let connection = Arc::new(SyntheticConnection {
            identity: identity.clone(),
            capabilities: runtime.spec.capabilities.clone(),
            history: Mutex::new(history),
            runtime,
        });
        Ok(AttachedInstance {
            identity,
            capabilities: connection.capabilities.clone(),
            features: Default::default(),
            connection,
        })
    }
}

struct SyntheticConnection {
    identity: InstanceIdentity,
    capabilities: CapabilitySet,
    /// Sent and pre-seeded messages, shared with exact reads and replies.
    history: Mutex<Vec<HistoryMessage>>,
    runtime: Arc<Runtime>,
}

fn sessions_snapshot(runtime: &Runtime) -> Vec<SessionSummary> {
    runtime
        .sessions
        .lock()
        .unwrap_or_else(|poisoned| poisoned.into_inner())
        .clone()
}

#[async_trait]
impl AgentConnection for SyntheticConnection {
    fn identity(&self) -> &InstanceIdentity {
        &self.identity
    }

    fn capabilities(&self) -> &CapabilitySet {
        &self.capabilities
    }

    async fn probe_live(&self) -> bool {
        let current = self
            .runtime
            .incarnation
            .read()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        *current == self.identity.incarnation
    }

    async fn create_session(
        &self,
        request: crate::CreateRequest,
    ) -> Result<crate::CreatedSession, AdapterError> {
        if !self.capabilities.contains(&OperationKind::CreateSession) {
            return Err(AdapterError::Unsupported);
        }
        if let Some(gate) = &self.runtime.spec.create_gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        self.runtime.create_count.fetch_add(1, Ordering::SeqCst);
        if let Some(error) = self.runtime.create_failure.lock().unwrap().take() {
            return Err(error);
        }
        Ok(crate::CreatedSession {
            native_id: request
                .preferred_session
                .unwrap_or_else(|| NativeSessionId(format!("created-{}", request.request_id))),
            title: "Created session".into(),
            warning: None,
        })
    }

    async fn list_sessions(&self, cursor: Option<String>) -> Result<SessionPage, AdapterError> {
        let call = self.runtime.list_calls.fetch_add(1, Ordering::SeqCst);
        let gate = self
            .runtime
            .list_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        if let Some(gate) = gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        let mode = *self
            .runtime
            .inventory_mode
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let sessions = sessions_snapshot(&self.runtime);
        Ok(match mode {
            InventoryMode::Complete => complete_page(sessions),
            InventoryMode::Partial => SessionPage {
                sessions,
                next_cursor: None,
                completeness: Completeness::Partial,
            },
            InventoryMode::Empty => complete_page(Vec::new()),
            InventoryMode::StallAfterFirst => {
                if call == 0 {
                    SessionPage {
                        sessions,
                        next_cursor: Some("synthetic-page-2".to_string()),
                        completeness: Completeness::Partial,
                    }
                } else {
                    SessionPage {
                        sessions,
                        next_cursor: None,
                        completeness: Completeness::Complete,
                    }
                }
            }
            InventoryMode::Paged(size) => {
                let size = size.max(1);
                let start = cursor
                    .as_deref()
                    .and_then(|value| value.strip_prefix("synthetic-page-"))
                    .and_then(|value| value.parse::<usize>().ok())
                    .unwrap_or(0)
                    .min(sessions.len());
                let end = start.saturating_add(size).min(sessions.len());
                let next_cursor = (end < sessions.len()).then(|| format!("synthetic-page-{end}"));
                SessionPage {
                    sessions: sessions[start..end].to_vec(),
                    completeness: if next_cursor.is_some() {
                        Completeness::Partial
                    } else {
                        Completeness::Complete
                    },
                    next_cursor,
                }
            }
        })
    }

    async fn read_history(
        &self,
        _session: &NativeSessionId,
        _cursor: Option<HistoryCursor>,
        _limit: usize,
    ) -> Result<HistoryPage, AdapterError> {
        #[cfg(test)]
        if let Some(error) = self.runtime.spec.read_history_error {
            return Err(error());
        }
        if let Some(delay) = self.runtime.spec.read_delay {
            tokio::time::sleep(delay).await;
        }
        if let Some(gate) = &self.runtime.spec.read_gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        Ok(HistoryPage {
            head_cursor: None,
            messages: self
                .history
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .clone(),
            next_cursor: None,
            complete: true,
        })
    }

    async fn read_history_exact(
        &self,
        _session: &NativeSessionId,
        message_id: &str,
    ) -> Result<Option<HistoryMessage>, AdapterError> {
        #[cfg(test)]
        if let Some(error) = self.runtime.spec.read_history_error {
            return Err(error());
        }
        Ok(self
            .history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .iter()
            .find(|message| message.message_id == message_id)
            .cloned())
    }

    async fn read_message_reply(
        &self,
        _session: &NativeSessionId,
        submitted_message_id: &str,
    ) -> Result<MessageReplyEvidence, AdapterError> {
        let history = self
            .history
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        let Some(message) = history
            .iter()
            .find(|message| message.message_id == submitted_message_id)
        else {
            return Ok(MessageReplyEvidence::Uncertain);
        };
        Ok(MessageReplyEvidence::Committed {
            message_id: message.message_id.clone(),
            source_locator: format!("synthetic:{}", message.message_id),
            projection_id: "whalerein/synthetic/v1".into(),
        })
    }

    async fn read_state(&self, session: &NativeSessionId) -> Result<RuntimeState, AdapterError> {
        self.runtime.state_reads.fetch_add(1, Ordering::SeqCst);
        let phase = self
            .runtime
            .runtime_phase
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone();
        let gate = self
            .runtime
            .state_gate
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .take();
        if let Some(gate) = gate {
            gate.signal_entered();
            gate.wait_release().await;
            return Ok(RuntimeState {
                session: session.clone(),
                phase,
                turn: None,
                selected_model: None,
                selected_effort: None,
                model_read: self.runtime.spec.model_read.clone(),
            });
        }
        Ok(RuntimeState {
            session: session.clone(),
            phase,
            turn: None,
            selected_model: None,
            selected_effort: None,
            model_read: self.runtime.spec.model_read.clone(),
        })
    }

    async fn read_wait_state(
        &self,
        _session: &NativeSessionId,
    ) -> Result<crate::WaitState, AdapterError> {
        #[cfg(test)]
        if let Some(error) = self.runtime.spec.wait_error {
            return Err(error());
        }
        self.runtime
            .spec
            .wait_state
            .clone()
            .ok_or(AdapterError::Unsupported)
    }

    async fn wait_session(
        &self,
        session: &NativeSessionId,
        _wait_id: &str,
        timeout: Duration,
        mut cancel: tokio::sync::oneshot::Receiver<()>,
    ) -> Result<crate::WaitObservation, AdapterError> {
        let state = self.read_wait_state(session).await?;
        let reason = if !state.pending_input.is_empty() {
            crate::WaitReason::InputRequired
        } else if !state.running {
            crate::WaitReason::Idle
        } else {
            tokio::select! {
                _ = &mut cancel => return Err(AdapterError::Transport("wait cancelled".into())),
                _ = tokio::time::sleep(timeout) => crate::WaitReason::Timeout,
            }
        };
        Ok(crate::WaitObservation { reason, state })
    }

    async fn watch(
        &self,
        _session: &NativeSessionId,
        _interests: Interests,
    ) -> Result<WatchStream, AdapterError> {
        let (sender, receiver) = mpsc::channel(1024);
        self.runtime.lock().push(sender);
        Ok(WatchStream {
            baseline: None,
            events: receiver,
        })
    }

    async fn models(&self, _session: &NativeSessionId) -> Result<ModelCatalog, AdapterError> {
        Ok(ModelCatalog {
            groups: vec![crate::ModelGroup {
                id: "synthetic".into(),
                name: "Synthetic".into(),
                models: vec![ModelOption {
                    id: "synthetic-model".into(),
                    label: "Synthetic".into(),
                    efforts: vec!["low".into(), "high".into()],
                    default_effort: Some("low".into()),
                }],
            }],
            ..Default::default()
        })
    }

    async fn queue(
        &self,
        _session: &NativeSessionId,
    ) -> Result<crate::QueueSnapshot, AdapterError> {
        Ok(crate::QueueSnapshot {
            available: true,
            running: false,
            entries: self.runtime.spec.queue.clone(),
        })
    }

    async fn approvals(
        &self,
        _session: Option<&NativeSessionId>,
    ) -> Result<Vec<ApprovalRequest>, AdapterError> {
        self.runtime
            .approval_list_reads
            .fetch_add(1, Ordering::SeqCst);
        #[cfg(any(test, feature = "test-support"))]
        if let Some(error) = *self
            .runtime
            .approval_list_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return Err(error());
        }
        if let Some(gate) = &self.runtime.spec.approval_list_gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        Ok(self
            .runtime
            .approvals
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    async fn questions(
        &self,
        _session: Option<&NativeSessionId>,
    ) -> Result<Vec<QuestionRequest>, AdapterError> {
        #[cfg(test)]
        if let Some(error) = *self
            .runtime
            .question_list_failure
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
        {
            return Err(error());
        }
        Ok(self
            .runtime
            .questions
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone())
    }

    #[cfg(test)]
    fn supports_question_inventory(&self) -> bool {
        !self.runtime.spec.question_read_unsupported
    }

    #[cfg(test)]
    fn supports_question_batches(&self) -> bool {
        self.runtime
            .question_inventory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .is_some()
    }

    #[cfg(test)]
    async fn question_batches(
        &self,
        _session: &NativeSessionId,
    ) -> Result<crate::question::NativeQuestionInventory, AdapterError> {
        if let Some(gate) = &self.runtime.spec.read_gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        if let Some(error) = self.runtime.spec.question_read_error {
            return Err(error());
        }
        let mut inventory = self
            .runtime
            .question_inventory
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .clone()
            .ok_or(AdapterError::Unsupported)?;
        let answered = self.runtime.answered.lock().unwrap();
        inventory.batches.retain_mut(|batch| {
            if batch.deferred_content.is_some() {
                batch.questions.clear();
            }
            if !answered.contains(&batch.native_id) {
                return true;
            }
            inventory.stamp.revision += 1;
            if batch.phase == crate::question::NativeQuestionPhase::Open {
                return false;
            }
            batch.phase = crate::question::NativeQuestionPhase::ReplyQueued;
            batch.version += 1;
            batch.native_guard.push_str("-queued");
            batch.answerable = false;
            true
        });
        Ok(inventory)
    }

    #[cfg(test)]
    async fn question_content(
        &self,
        batch: &crate::question::NativeQuestionBatch,
        _content: crate::question::NativeQuestionContent,
    ) -> Result<Vec<crate::question::NativeQuestionItem>, AdapterError> {
        self.runtime
            .spec
            .question_inventory
            .as_ref()
            .and_then(|inventory| {
                inventory.batches.iter().find(|source| {
                    source.native_id == batch.native_id
                        && source.session == batch.session
                        && source.native_guard == batch.native_guard
                })
            })
            .map(|source| source.questions.clone())
            .ok_or(AdapterError::Unsupported)
    }

    #[cfg(test)]
    fn supports_question_answer_cancellation(&self) -> bool {
        self.runtime.spec.question_inventory.is_some()
    }

    #[cfg(test)]
    async fn answer_question_batch(
        &self,
        batch: &crate::question::NativeQuestionBatch,
        answers: &[crate::question::BatchAnswerItem],
        cancel: Option<tokio::sync::oneshot::Receiver<()>>,
    ) -> Result<ExecutionOutcome, AdapterError> {
        if let (Some(gate), Some(cancel)) = (&self.runtime.spec.execute_gate, cancel) {
            gate.signal_entered();
            tokio::select! {
                _ = cancel => return Ok(ExecutionOutcome::Unknown { detail: "synthetic cancelled answer".into() }),
                _ = gate.wait_release() => {}
            }
        }
        match answers
            .first()
            .and_then(|answer| answer.selected.first())
            .map(String::as_str)
        {
            Some("expired") => {
                return Ok(ExecutionOutcome::Rejected {
                    code: crate::types::RejectCode::Expired,
                    detail: "native fixture expired".into(),
                })
            }
            Some("transport") => {
                return Err(AdapterError::Transport("fixture response lost".into()))
            }
            _ => {}
        }
        let mut answered = self.runtime.answered.lock().unwrap();
        if !answered.insert(batch.native_id.clone()) {
            return Ok(ExecutionOutcome::Rejected {
                code: crate::types::RejectCode::Conflict,
                detail: "batch already answered".into(),
            });
        }
        assert_eq!(
            answers
                .iter()
                .map(|answer| answer.id.as_str())
                .collect::<Vec<_>>(),
            ["second", "first"]
        );
        self.runtime.answer_count.fetch_add(1, Ordering::SeqCst);
        Ok(ExecutionOutcome::Confirmed(Receipt::new(
            "synthetic native question receipt",
        )))
    }

    async fn composer_commands(
        &self,
        _session: Option<&crate::NativeSessionId>,
    ) -> Result<Vec<crate::ComposerCommand>, AdapterError> {
        if !self
            .capabilities
            .contains(&OperationKind::ListComposerCommands)
        {
            return Err(AdapterError::Unsupported);
        }
        Ok(self.runtime.spec.composer_commands.clone())
    }

    async fn execute(&self, command: NativeCommand) -> Result<ExecutionOutcome, AdapterError> {
        if let Some(gate) = &self.runtime.spec.execute_gate {
            gate.signal_entered();
            gate.wait_release().await;
        }
        self.runtime.execute_count.fetch_add(1, Ordering::SeqCst);
        if self.runtime.spec.disconnect_after_admit {
            return Err(AdapterError::Transport(
                "synthetic transport loss after admission".to_string(),
            ));
        }
        if let NativeCommand::Send {
            request_id, input, ..
        } = command
        {
            #[cfg(test)]
            self.runtime
                .sent_inputs
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(input.clone());
            let text = match input {
                TurnInput::Text(text) => text,
                TurnInput::WithImages { text, .. }
                | TurnInput::Deliver { text, .. }
                | TurnInput::Content { text, .. } => text,
                // Steering updates an existing turn; it is not a new user
                // message and must not change history identity.
                TurnInput::Steer { .. } => {
                    return Ok(ExecutionOutcome::Confirmed(Receipt::new(
                        "synthetic-receipt",
                    )))
                }
            };
            self.history
                .lock()
                .unwrap_or_else(|poisoned| poisoned.into_inner())
                .push(HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: request_id.clone(),
                    delivery_id: None,
                    role: "user".into(),
                    blocks: vec![HistoryBlock::Text { text: text.clone() }],
                    text,
                });
            return Ok(ExecutionOutcome::Confirmed(
                Receipt::new("synthetic-receipt").with_message(
                    request_id.clone(),
                    format!("synthetic:{request_id}"),
                    "whalerein/synthetic/v1",
                ),
            ));
        }
        if let NativeCommand::SetModel { model, effort, .. } = command {
            if let Some((provider, model)) = model.split_once('/') {
                if provider == "unavailable" {
                    return Ok(ExecutionOutcome::Rejected {
                        code: crate::RejectCode::InvalidRequest,
                        detail: "synthetic provider is unavailable".into(),
                    });
                }
                let mut receipt = Receipt::new("synthetic-model-receipt");
                receipt.model_selection = Some(Box::new(crate::ModelSelectionReceipt {
                    provider: provider.into(),
                    model: model.into(),
                    effort,
                    effect_scope: "session_and_source_default_attempt".into(),
                    default_persistence: "unconfirmed".into(),
                }));
                return Ok(ExecutionOutcome::Confirmed(receipt));
            }
        }
        Ok(ExecutionOutcome::Confirmed(Receipt::new(
            "synthetic-receipt",
        )))
    }

    async fn resolve_approval(
        &self,
        request: &ApprovalRequest,
        _decision: Decision,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let guard = self
            .runtime
            .guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&request.native_id)
            .cloned();
        if guard.as_deref() != Some(request.native_guard.as_str()) {
            return Ok(ExecutionOutcome::Rejected {
                code: crate::types::RejectCode::StaleTarget,
                detail: "native approval guard is stale".to_string(),
            });
        }
        let mut resolved = self
            .runtime
            .resolved
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !resolved.insert(request.native_id.clone()) {
            return Ok(ExecutionOutcome::Rejected {
                code: crate::types::RejectCode::Conflict,
                detail: "approval was already resolved".to_string(),
            });
        }
        drop(resolved);
        self.runtime.resolve_count.fetch_add(1, Ordering::SeqCst);
        Ok(ExecutionOutcome::Confirmed(Receipt::new(
            "approval-resolved".to_string(),
        )))
    }

    async fn open_attachment(
        &self,
        _session: &NativeSessionId,
        reference: &crate::NativeAttachmentRef,
    ) -> Result<crate::SourceAttachment, AdapterError> {
        self.runtime
            .attachment_open_count
            .fetch_add(1, Ordering::SeqCst);
        #[cfg(test)]
        if let Some(error) = self.runtime.spec.attachment_open_error {
            return Err(error());
        }
        let attachment = self
            .runtime
            .spec
            .attachments
            .iter()
            .find(|attachment| attachment.reference == reference.attachment_id)
            .ok_or_else(|| AdapterError::AttachmentRejected("unknown attachment".into()))?;
        Ok(crate::SourceAttachment {
            native_handle: attachment.reference.clone(),
            media_type: attachment.media_type.clone(),
            name: attachment.name.clone(),
            size: attachment
                .declared_size
                .unwrap_or(attachment.data.len() as u64),
        })
    }

    async fn pull_attachment(
        &self,
        handle: &str,
        offset: u64,
        max_bytes: u32,
    ) -> Result<crate::SourceAttachmentChunk, AdapterError> {
        #[cfg(test)]
        if let Some(error) = self.runtime.spec.attachment_pull_error_fn {
            return Err(error());
        }
        use sha2::{Digest, Sha256};
        self.runtime
            .max_pull_bytes
            .fetch_max(max_bytes as usize, Ordering::SeqCst);
        let attachment = self
            .runtime
            .spec
            .attachments
            .iter()
            .find(|attachment| attachment.reference == handle)
            .ok_or_else(|| AdapterError::AttachmentRejected("unknown attachment".into()))?;
        if attachment.pull_error {
            return Err(AdapterError::AttachmentRejected(
                "synthetic pull failure".into(),
            ));
        }
        let start = usize::try_from(offset)
            .map_err(|_| AdapterError::AttachmentRejected("offset overflow".into()))?;
        if start > attachment.data.len() {
            return Err(AdapterError::AttachmentRejected(
                "offset out of range".into(),
            ));
        }
        let end = start
            .saturating_add(max_bytes as usize)
            .min(attachment.data.len());
        let data = attachment.data[start..end].to_vec();
        let final_chunk = end == attachment.data.len();
        Ok(crate::SourceAttachmentChunk {
            data,
            offset,
            total_size: attachment.data.len() as u64,
            final_chunk,
            sha256: final_chunk.then(|| Sha256::digest(&attachment.data).to_vec()),
        })
    }

    async fn close_attachment(&self, _handle: &str, _cancel: bool) -> Result<(), AdapterError> {
        self.runtime
            .attachment_close_count
            .fetch_add(1, Ordering::SeqCst);
        Ok(())
    }

    async fn answer_question(
        &self,
        request: &QuestionRequest,
        _answer: QuestionAnswer,
    ) -> Result<ExecutionOutcome, AdapterError> {
        let guard = self
            .runtime
            .guards
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner())
            .get(&request.native_id)
            .cloned();
        if guard.as_deref() != Some(request.native_guard.as_str()) {
            return Ok(ExecutionOutcome::Rejected {
                code: crate::types::RejectCode::StaleTarget,
                detail: "native question guard is stale".to_string(),
            });
        }
        let mut answered = self
            .runtime
            .answered
            .lock()
            .unwrap_or_else(|poisoned| poisoned.into_inner());
        if !answered.insert(request.native_id.clone()) {
            return Ok(ExecutionOutcome::Rejected {
                code: crate::types::RejectCode::Conflict,
                detail: "question was already answered".to_string(),
            });
        }
        drop(answered);
        self.runtime.answer_count.fetch_add(1, Ordering::SeqCst);
        Ok(ExecutionOutcome::Confirmed(Receipt::new(
            "question-answered".to_string(),
        )))
    }
}

/// Convenience session summary for fixtures.
pub fn session(
    native_id: &str,
    title: &str,
    proved: bool,
    verified_target: bool,
    store_id: Option<&str>,
) -> SessionSummary {
    SessionSummary {
        native_id: NativeSessionId(native_id.to_string()),
        title: title.to_string(),
        cwd: None,
        updated_at_unix_ms: 1_700_000_000_000,
        scope: ScopeProof {
            store_id: store_id.map(str::to_string),
            proved_membership: proved,
            evidence: "synthetic".to_string(),
        },
        verified_target,
        running: false,
        queued_prompts: 0,
        archived: false,
        needs_confirmation: false,
    }
}

#[cfg(test)]
mod tests {
    use super::*;

    #[test]
    fn gate_signals_and_releases() {
        let gate = Gate::new();
        gate.signal_entered();
        gate.release();
        // Both semaphores now hold a permit and can be consumed.
        let runtime = tokio::runtime::Builder::new_current_thread()
            .build()
            .expect("runtime");
        runtime.block_on(async {
            gate.wait_entered().await;
            gate.wait_release().await;
        });
    }

    #[test]
    fn candidates_are_stable_and_opaque() {
        let spec = SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", StoreKind::Isolated);
        let adapter = SyntheticAdapter::new(vec![spec]);
        let candidate = adapter.candidate("reg-a").expect("candidate");
        assert_eq!(candidate.registration_key, "reg-a");
        assert!(!candidate.endpoint.descriptor.is_empty());
    }

    #[tokio::test]
    async fn connection_surface_returns_typed_values() {
        let mut spec =
            SyntheticInstanceSpec::new("reg-a", "Instance A", "fp-a", StoreKind::Isolated)
                .with_send()
                .with_session(session("native-1", "One", true, true, None))
                .with_attachment("att-1", "text/plain", "note.txt", b"hello".to_vec())
                .with_history(vec![HistoryMessage {
                    origin_attempt: None,
                    authored_at_unix_ms: 0,
                    message_id: "m1".into(),
                    delivery_id: None,
                    role: "user".into(),
                    text: "hello".into(),
                    blocks: Vec::new(),
                }])
                .with_approval(ApprovalRequest {
                    native_id: "approval-1".into(),
                    session: NativeSessionId("native-1".into()),
                    turn: None,
                    tool_name: "bash".into(),
                    call_id: "call".into(),
                    reason: "test".into(),
                    version: 1,
                    expires_at_unix_ms: 10,
                    native_guard: "guard".into(),
                })
                .with_question(QuestionRequest {
                    native_id: "question-1".into(),
                    session: NativeSessionId("native-1".into()),
                    turn: None,
                    prompt: "?".into(),
                    options: Vec::new(),
                    allows_free_text: true,
                    answers: None,
                    version: 1,
                    expires_at_unix_ms: 10,
                    native_guard: "q-guard".into(),
                });
        spec.read_delay = Some(Duration::from_millis(1));
        let adapter = SyntheticAdapter::new(vec![spec]);
        let candidate = adapter.candidate("reg-a").expect("candidate");
        let attached = adapter.attach(&candidate).await.expect("attach");
        assert_eq!(attached.identity.product_key, "synthetic");
        assert!(attached.connection.supports(&OperationKind::Send));
        let page = attached.connection.list_sessions(None).await.expect("list");
        assert_eq!(page.sessions.len(), 1);
        let history = attached
            .connection
            .read_history(&NativeSessionId("native-1".into()), None, 10)
            .await
            .expect("history");
        assert_eq!(history.messages.len(), 1);
        let state = attached
            .connection
            .read_state(&NativeSessionId("native-1".into()))
            .await
            .expect("state");
        assert_eq!(state.phase, "idle");
        let models = attached
            .connection
            .models(&NativeSessionId("native-1".into()))
            .await
            .expect("models");
        assert_eq!(models.groups[0].models.len(), 1);
        assert!(attached
            .connection
            .queue(&NativeSessionId("native-1".into()))
            .await
            .expect("queue")
            .entries
            .is_empty());
        assert_eq!(
            attached
                .connection
                .approvals(None)
                .await
                .expect("approvals")
                .len(),
            1
        );
        assert_eq!(
            attached
                .connection
                .questions(None)
                .await
                .expect("questions")
                .len(),
            1
        );
        let opened = attached
            .connection
            .open_attachment(
                &NativeSessionId("native-1".into()),
                &crate::NativeAttachmentRef {
                    attachment_id: "att-1".into(),
                    media_type: "text/plain".into(),
                    width: None,
                    height: None,
                    bytes: None,
                    name: None,
                },
            )
            .await
            .expect("open attachment");
        assert_eq!(opened.size, 5);
        let chunk = attached
            .connection
            .pull_attachment(&opened.native_handle, 0, 64)
            .await
            .expect("pull attachment");
        assert_eq!(chunk.data, b"hello");
        assert!(chunk.final_chunk);
        assert!(attached
            .connection
            .pull_attachment("missing", 0, 1)
            .await
            .is_err());
        assert!(attached
            .connection
            .open_attachment(
                &NativeSessionId("native-1".into()),
                &crate::NativeAttachmentRef {
                    attachment_id: "missing".into(),
                    media_type: "text/plain".into(),
                    width: None,
                    height: None,
                    bytes: None,
                    name: None,
                },
            )
            .await
            .is_err());
        attached
            .connection
            .close_attachment(&opened.native_handle, true)
            .await
            .expect("close attachment");
    }

    #[tokio::test]
    async fn unknown_endpoint_and_missing_runtime_are_rejected() {
        let adapter = SyntheticAdapter::new(Vec::new());
        let candidate = AgentCandidate {
            product: "synthetic".into(),
            agent_key: "missing".into(),
            profile: "missing".into(),
            locator: None,
            display_hint: "missing".into(),
            instance_id: None,
            registration_key: "missing".into(),
            label: "Missing".into(),
            endpoint: EndpointRef {
                fingerprint: "missing".into(),
                descriptor: "missing".into(),
            },
            store: StoreKind::Isolated,
            install: InstallState::NotInstalled,
            live: false,
        };
        assert!(adapter.attach(&candidate).await.is_err());
        assert!(adapter.candidate("missing").is_none());
        assert_eq!(
            adapter.emit(
                "missing",
                SourceEvent::Gap {
                    scope: "missing".into(),
                    reason: "none".into(),
                }
            ),
            0
        );
        assert_eq!(adapter.execute_count("missing"), 0);
        assert_eq!(adapter.resolve_count("missing"), 0);
        assert_eq!(adapter.answer_count("missing"), 0);
    }
}
